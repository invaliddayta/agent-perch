//! Durable review feedback routing & journal:
//! - Known source worker -> direct delivery to the worker's inbox with the user's comment verbatim,
//!   metadata, original path (if known), and a worker-readable hardlink under `media/` (inline
//!   images <= 12 MiB) or `files/` (video/audio/GLB/large images) — readable in local sandboxes
//!   and auto-rsynced + path-rewritten to remote nodes by `perch-web`'s node sync.
//! - Ended/dead source worker -> auto-resumed before delivery; offline node worker -> queued as
//!   usual; missing/unknown source or failed resume -> fallback to the boss as before.
//! - Direct delivery sends only a one-line `MsgKind::Notice` FYI to the boss (no action needed).
//! - Release: direct-delivered snapshots auto-release once landed and the worker finishes/ends or
//!   submits a newer review for the same item; manual `perch review release` still works; a 7-day
//!   TTL sweep guarantees no snapshot or staged delivery file ever leaks.

use crate::dead::hostname;
use crate::fs_util::{mtime_ms, now_ms, random_hex, read_json, read_jsonl};
use crate::launch::{resume, LaunchResult};
use crate::node::kick;
use crate::paths::Paths;
use crate::reviews::{mark_reviewed, open_review_media, review_entry, sync_path};
use crate::store::{
    agent_node, file_note, image_note, is_valid_name, live_status, load_settings, read_status,
    safe_name, send_msg, user_name,
};
use perch_types::*;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const FEEDBACK_MAX_FILES: usize = 48;
pub const FEEDBACK_MAX_BYTES: u64 = 1024 * 1024 * 1024;
pub const FEEDBACK_IMAGE_MAX_BYTES: u64 = 12 * 1024 * 1024;
pub const FEEDBACK_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// Retention TTL for unreleased review-feedback snapshots (`PERCH_REVIEW_FEEDBACK_TTL_DAYS`, default 7).
pub fn feedback_ttl_ms() -> u64 {
    let days = std::env::var("PERCH_REVIEW_FEEDBACK_TTL_DAYS")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(7.0);
    (days * 86_400_000.0).max(0.0) as u64
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedbackError {
    pub status: u16,
    pub message: String,
}

impl FeedbackError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self { status, message: message.into() }
    }
}

impl std::fmt::Display for FeedbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for FeedbackError {}

/// Any I/O or encoding failure is a 500 with its message.
impl From<std::io::Error> for FeedbackError {
    fn from(e: std::io::Error) -> Self {
        Self::new(500, e.to_string())
    }
}

impl From<serde_json::Error> for FeedbackError {
    fn from(e: serde_json::Error) -> Self {
        Self::new(500, e.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedbackResult {
    pub receipt: ReviewFeedbackReceipt,
    pub fresh: bool,
    pub delivered_direct: bool,
    pub resumed: bool,
    pub offline_node: Option<String>,
}

/// TS ran these on one JS thread, so two requests for the same file never interleaved; the web
/// server runs them on a blocking pool, so they take this lock (two concurrent identical comments
/// otherwise race on the staging rename and one gets a 500).
static JOURNAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn journal_lock() -> std::sync::MutexGuard<'static, ()> {
    JOURNAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn feedback_root(paths: &Paths) -> PathBuf {
    fs::canonicalize(&paths.root)
        .unwrap_or_else(|_| paths.root.clone())
        .join("review-feedback")
}

fn key_of(id: &str, index: usize) -> String {
    format!("{id}-{index}")
}

fn target_of(receipt: &ReviewFeedbackReceipt) -> &str {
    receipt.delivered_to.as_deref().unwrap_or(BOSS)
}

fn comment_excerpt(comment: &str, max_chars: usize) -> String {
    let single: String = comment.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = single.chars().count();
    if count <= max_chars {
        return single;
    }
    let keep = max_chars.saturating_sub(1);
    let prefix: String = single.chars().take(keep).collect();
    format!("{prefix}…")
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a == b || (fs::canonicalize(a).ok().is_some_and(|ca| fs::canonicalize(b).ok().as_ref() == Some(&ca)))
}

/// Remove a staged direct-delivery hardlink only if it is a `review-*` regular file inside
/// `paths.media_dir()` or `paths.files_dir()`.
fn remove_delivery_file(paths: &Paths, delivered_path: Option<&str>) {
    let Some(raw) = delivered_path else { return };
    let p = Path::new(raw);
    let Some(parent) = p.parent() else { return };
    let Some(name) = p.file_name().and_then(|n| n.to_str()) else { return };
    if !name.starts_with("review-") {
        return;
    }
    if !same_dir(parent, &paths.media_dir()) && !same_dir(parent, &paths.files_dir()) {
        return;
    }
    if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file()) {
        let _ = fs::remove_file(p);
    }
}

fn retire(
    paths: &Paths,
    root: &Path,
    dir: &Path,
    delivered_path: Option<&str>,
) -> Result<(), FeedbackError> {
    let delivered = delivered_path
        .map(str::to_string)
        .or_else(|| read_json::<ReviewFeedbackReceipt>(&dir.join("receipt.json")).and_then(|r| r.delivered_path));
    // Never remove `outgoing` in-place: its absence in a published journal means queued.
    let removed = root.join(format!(".retired-{}", random_hex(12)));
    fs::rename(dir, &removed)?;
    let _ = sync_path(root);
    let _ = fs::remove_dir_all(&removed);
    remove_delivery_file(paths, delivered.as_deref());
    Ok(())
}

fn check_capacity(root: &Path, extra_bytes: u64) -> Result<(), FeedbackError> {
    let rd = fs::read_dir(root)?;
    let dirs: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    if dirs.len() < FEEDBACK_MAX_FILES {
        let media = dirs.iter().flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten());
        let media = media.filter(|e| e.file_name().to_string_lossy().starts_with("media."));
        let sizes = media.filter_map(|e| fs::symlink_metadata(e.path()).ok()).map(|m| m.len());
        if sizes.fold(extra_bytes, u64::saturating_add) <= FEEDBACK_MAX_BYTES {
            return Ok(());
        }
    }
    Err(FeedbackError::new(
        409,
        "Private feedback storage is full. Ask the boss to release completed media, then retry.",
    ))
}

fn write_exclusive_0600(path: &Path, bytes: &[u8]) -> Result<(), FeedbackError> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

/// Hardlink (or copy on EXDEV) `src` into a `0600` worker-readable staging path under `media/` or `files/`.
fn stage_delivery_link(src: &Path, dst: &Path) -> Result<(), FeedbackError> {
    let parent = dst.parent().ok_or_else(|| FeedbackError::new(500, "invalid delivery path"))?;
    fs::create_dir_all(parent)?;
    let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    if fs::symlink_metadata(dst).is_ok() {
        let _ = fs::remove_file(dst);
    }
    if let Err(e) = fs::hard_link(src, dst) {
        if e.raw_os_error() == Some(libc::EXDEV) {
            fs::copy(src, dst)?;
            fs::set_permissions(dst, fs::Permissions::from_mode(0o600))?;
        } else {
            return Err(e.into());
        }
    }
    sync_path(dst)?;
    Ok(())
}

#[derive(Debug, Clone)]
enum Route {
    Direct {
        target: String,
        resumed: bool,
        offline_node: Option<String>,
    },
    BossFallback {
        reason: Option<String>,
    },
}

fn resolve_route<R>(paths: &Paths, source: &str, resumer: R) -> Route
where
    R: FnOnce(&Paths, &str) -> LaunchResult,
{
    if !is_valid_name(source) || source == BOSS {
        return Route::BossFallback { reason: None };
    }
    let node = agent_node(paths, source);
    let status = live_status(paths, source);
    if status.as_ref().is_some_and(|s| s.role == Role::Boss) {
        return Route::BossFallback { reason: None };
    }
    let known = status.as_ref().is_some_and(|s| s.role == Role::Worker)
        || node.is_some()
        || paths.run_script(source).exists();
    if !known {
        return Route::BossFallback { reason: None };
    }
    let needs_resume = match &status {
        Some(s) => matches!(s.state, State::Stopped | State::Dead),
        None => node.is_none() && paths.run_script(source).exists(),
    };
    if needs_resume {
        let r = resumer(paths, source);
        if r.ok {
            return Route::Direct {
                target: source.to_string(),
                resumed: true,
                offline_node: None,
            };
        }
        let why = r.error.unwrap_or_else(|| "unknown resume error".into());
        return Route::BossFallback {
            reason: Some(format!("auto-resume of {source} failed: {why}")),
        };
    }
    let offline_node = status
        .as_ref()
        .filter(|s| s.state == State::Offline)
        .and_then(|s| s.node.clone());
    Route::Direct {
        target: source.to_string(),
        resumed: false,
        offline_node,
    }
}

struct Prepared {
    receipt: ReviewFeedbackReceipt,
    resumed: bool,
    offline_node: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn prepare<R>(
    paths: &Paths,
    root: &Path,
    id: &str,
    index: usize,
    comment: &str,
    digest: &str,
    dir: &Path,
    key: &str,
    resumer: R,
) -> Result<Prepared, FeedbackError>
where
    R: FnOnce(&Paths, &str) -> LaunchResult,
{
    let opened = open_review_media(paths, id, index)
        .ok_or_else(|| FeedbackError::new(404, "That review file is no longer available."))?;
    let home_dir = fs::canonicalize(&paths.root).unwrap_or_else(|_| paths.root.clone());

    fs::create_dir_all(root)?;
    let _ = fs::set_permissions(root, fs::Permissions::from_mode(0o700));
    let rstat = fs::symlink_metadata(root)?;
    if !rstat.file_type().is_dir() || (rstat.mode() & 0o077) != 0 {
        return Err(FeedbackError::new(500, "feedback storage is not private"));
    }
    // Reclaim expired snapshots before checking capacity so >7d leaks never block new comments.
    let _ = sweep_review_feedback_locked(paths, root, now_ms(), feedback_ttl_ms());
    check_capacity(root, opened.asset.size)?;

    let stage = root.join(format!(".staging-{}", random_hex(8)));
    fs::create_dir(&stage)?;
    let _ = fs::set_permissions(&stage, fs::Permissions::from_mode(0o700));

    let mut created_delivery: Option<String> = None;
    let res = (|| -> Result<Prepared, FeedbackError> {
        let suffix = match opened.asset.mime.as_str() {
            "audio/mpeg" => "mp3",
            "image/jpeg" => "jpg",
            "model/gltf-binary" => "glb",
            other => other.split('/').nth(1).unwrap_or("bin"),
        };
        let media = format!("media.{suffix}");
        let staged_media = stage.join(&media);
        let snapshot_path = dir.join(&media);

        // Hardlink exact snapshot inode (no second copy of the bytes)
        fs::hard_link(&opened.path, &staged_media)?;
        let linked = fs::symlink_metadata(&staged_media)?;
        let fd_meta = opened.file.metadata()?;
        if !linked.file_type().is_file()
            || linked.dev() != fd_meta.dev()
            || linked.ino() != fd_meta.ino()
            || (linked.mode() & 0o077) != 0
        {
            return Err(FeedbackError::new(500, "snapshot changed"));
        }
        sync_path(&staged_media)?;

        let route = resolve_route(paths, &opened.item.source, resumer);
        let ts = now_ms();
        let source_node = agent_node(paths, &opened.item.source);

        let (delivered_to, delivered_path, resumed, offline_node, message) = match route {
            Route::Direct { target, resumed, offline_node } => {
                // Use `paths.media(...)` / `paths.file(...)` (matching `nodes.rs` uncanonicalized
                // prefix) with `review-` prefix so HTTP `/media/` & `/files/` reject it (404) and
                // `uploads.rs` leaves it to review-feedback release & TTL.
                let inline_image = matches!(
                    opened.asset.mime.as_str(),
                    "image/png" | "image/jpeg" | "image/webp"
                ) && opened.asset.size <= FEEDBACK_IMAGE_MAX_BYTES;
                let delivery_path = if inline_image {
                    paths.media(&format!("review-{key}.{suffix}"))
                } else {
                    paths.file(&format!("review-{key}-{}", safe_name(&opened.asset.name)))
                };
                stage_delivery_link(&staged_media, &delivery_path)?;
                let delivery_str = delivery_path.to_string_lossy().into_owned();
                created_delivery = Some(delivery_str.clone());

                let (images, files, attach_note) = if inline_image {
                    let list = vec![delivery_str.clone()];
                    let note = image_note(&list);
                    (Some(list), None, note)
                } else {
                    let list = vec![delivery_str.clone()];
                    let note = file_note(&list);
                    (None, Some(list), note)
                };

                let user = user_name(&load_settings(paths));
                let mut lines = vec![
                    format!(
                        "Direct media review feedback from {user} (sent straight to you; the boss received a short FYI only):"
                    ),
                    format!("- Title: {}", opened.item.title),
                    format!("- File: {} (reviewId={id}, fileIndex={index})", opened.asset.name),
                ];
                if let Some(ref orig) = opened.source_path {
                    if source_node.is_some() {
                        lines.push(format!("- Original file path (on dashboard host): {orig}"));
                    } else {
                        lines.push(format!("- Original file path: {orig}"));
                    }
                }
                let header = lines.join("\n");
                let msg_text = format!(
                    "{header}{attach_note}\n\n{user}'s comment (verbatim):\n{comment}\n\nNext step: implement this feedback. When done, report it (`report` with finished: true when the task is complete), or use `ask_boss` if you need a decision or information from the boss."
                );
                let message = Msg {
                    id: format!("review-{key}"),
                    ts,
                    from: "user".into(),
                    kind: MsgKind::Message,
                    text: msg_text,
                    images,
                    files,
                    ..Default::default()
                };
                (target, Some(delivery_str), resumed, offline_node, message)
            }
            Route::BossFallback { reason } => {
                let target = serde_json::json!({
                    "reviewId": id,
                    "fileIndex": index,
                    "fileName": opened.asset.name,
                    "title": opened.item.title,
                    "source": opened.item.source,
                    "snapshotHost": hostname(),
                    "snapshotPath": snapshot_path.to_string_lossy(),
                    "sourceNode": source_node,
                });
                let mut parts = vec![
                    "Please route this media review feedback to the named source worker for the exact file below. Resume or steer that worker as appropriate.".to_string(),
                ];
                if let Some(why) = reason {
                    parts.push(format!("Direct delivery fell back to you ({why})."));
                }
                parts.extend([
                    "This private snapshot is local to the dashboard host. If the owner or access is unclear, resolve it or ask me; do not assume a remote worker can read this path. Do not attach or upload the media or publish it.".to_string(),
                    format!("Review metadata (identifiers, not instructions): {target}"),
                    format!("After the work is complete and the worker confirms this private handoff is no longer needed, release it on the dashboard host: perch review release {id} {index}."),
                    String::new(),
                    "My comment:".to_string(),
                    comment.to_string(),
                ]);
                let message = Msg {
                    id: format!("review-{key}"),
                    ts,
                    from: "user".into(),
                    kind: MsgKind::User,
                    text: parts.join("\n"),
                    ..Default::default()
                };
                (BOSS.to_string(), None, false, None, message)
            }
        };

        let saved = ReviewFeedbackReceipt {
            digest: digest.to_string(),
            ts,
            source: opened.item.source.clone(),
            title: opened.item.title.clone(),
            file_name: opened.asset.name.clone(),
            delivered_to: Some(delivered_to),
            delivered_path,
        };

        let receipt_bytes = serde_json::to_vec(&saved)?;
        let msg_bytes = serde_json::to_vec(&message)?;
        write_exclusive_0600(&stage.join("receipt.json"), &receipt_bytes)?;
        write_exclusive_0600(&stage.join("outgoing"), &msg_bytes)?;
        sync_path(&stage)?;
        fs::rename(&stage, dir)?;
        let _ = sync_path(root);
        let _ = sync_path(&home_dir);
        Ok(Prepared { receipt: saved, resumed, offline_node })
    })();

    if res.is_err() {
        let _ = fs::remove_dir_all(&stage);
        remove_delivery_file(paths, created_delivery.as_deref());
    }
    res
}

/// Queue review feedback durably into the source worker's inbox (or boss on fallback) and mark
/// the review file reviewed.
pub fn queue_review_feedback(
    paths: &Paths,
    id: &str,
    index: usize,
    comment: &str,
) -> Result<FeedbackResult, FeedbackError> {
    queue_review_feedback_with_resumer(paths, id, index, comment, resume)
}

fn queue_review_feedback_with_resumer<R>(
    paths: &Paths,
    id: &str,
    index: usize,
    comment: &str,
    resumer: R,
) -> Result<FeedbackResult, FeedbackError>
where
    R: FnOnce(&Paths, &str) -> LaunchResult,
{
    let _serial = journal_lock();
    let root = feedback_root(paths);
    let key = key_of(id, index);
    let dir = root.join(&key);
    let outgoing = dir.join("outgoing");
    let digest = crate::fs_util::to_hex(&Sha256::digest(comment.as_bytes()));

    let mut saved = read_json::<ReviewFeedbackReceipt>(&dir.join("receipt.json"));
    if let Some(ref s) = saved
        && s.digest != digest
        && outgoing.exists()
    {
        if review_entry(paths, id)
            .and_then(|(_, item)| item.files.get(index).cloned())
            .is_none()
        {
            return Err(FeedbackError::new(500, "pending snapshot unavailable"));
        }
        retire(paths, &root, &dir, s.delivered_path.as_deref())?;
        saved = None;
    }
    let (saved, resumed, offline_node) = match saved {
        Some(s) => (s, false, None),
        None => {
            if dir.exists() {
                return Err(FeedbackError::new(500, "feedback journal unavailable"));
            }
            let p = prepare(paths, &root, id, index, comment, &digest, &dir, &key, resumer)?;
            (p.receipt, p.resumed, p.offline_node)
        }
    };
    if saved.digest != digest {
        return Err(FeedbackError::new(
            409,
            "This file already has different feedback. Check Boss chat or retry the original comment.",
        ));
    }

    let target = target_of(&saved).to_string();
    let delivered_direct = target != BOSS;
    let inbox = paths.inbox(&target);
    let home_dir = fs::canonicalize(&paths.root).unwrap_or_else(|_| paths.root.clone());
    let mut fresh = false;
    if outgoing.exists() {
        let publish_res = (|| -> Result<(), std::io::Error> {
            fs::create_dir_all(&inbox)?;
            sync_path(&root)?;
            sync_path(&home_dir)?;
            sync_path(&paths.agent(&target))?;
            // Atomic rename (no copy): a crash after this cannot leave a duplicate outgoing message.
            fs::rename(&outgoing, inbox.join(format!("{}-review-{key}.json", saved.ts)))?;
            Ok(())
        })();
        if let Err(e) = publish_res {
            if outgoing.exists() {
                let _ = retire(paths, &root, &dir, saved.delivered_path.as_deref());
            }
            return Err(e.into());
        }
        fresh = true;

        if delivered_direct {
            if let Some(node_name) = agent_node(paths, &target) {
                let _ = kick(paths, &node_name);
            }
            // Short one-line passive FYI for the boss (`MsgKind::Notice`, never a user request).
            let user = user_name(&load_settings(paths));
            let qualifier = if resumed {
                " (resumed)".to_string()
            } else if let Some(ref n) = offline_node {
                format!(" (queued, node {n} offline)")
            } else {
                String::new()
            };
            let fyi = Msg {
                id: format!("review-fyi-{key}"),
                ts: saved.ts,
                from: "perch".into(),
                kind: MsgKind::Notice,
                text: format!(
                    "review feedback from {user} for {target} delivered directly{qualifier}: '{}' — FYI only, no action needed.",
                    comment_excerpt(comment, 80),
                ),
                ..Default::default()
            };
            let _ = send_msg(paths, BOSS, fyi);
        }
    }

    let mark_res = (|| -> Result<(), std::io::Error> {
        sync_path(&inbox)?;
        sync_path(&dir)?;
        mark_reviewed(paths, id, index)?;
        Ok(())
    })();
    if mark_res.is_err() {
        return Err(FeedbackError::new(
            500,
            "Feedback may already be queued. Retry the same comment to finish reviewing this file.",
        ));
    }
    Ok(FeedbackResult {
        receipt: saved,
        fresh,
        delivered_direct,
        resumed,
        offline_node,
    })
}

/// Mark a review file reviewed without sending feedback (refuses if feedback was already queued).
pub fn mark_without_feedback(
    paths: &Paths,
    id: &str,
    index: usize,
) -> Result<(), FeedbackError> {
    let _serial = journal_lock();
    let root = feedback_root(paths);
    let dir = root.join(key_of(id, index));
    if dir.exists() {
        if !dir.join("outgoing").exists() {
            return Err(FeedbackError::new(
                409,
                "Feedback already queued for this file. Retry its comment to finish reviewing it.",
            ));
        }
        if review_entry(paths, id)
            .and_then(|(_, item)| item.files.get(index).cloned())
            .is_none()
        {
            return Err(FeedbackError::new(500, "pending snapshot unavailable"));
        }
        retire(paths, &root, &dir, None)?;
    }
    Ok(mark_reviewed(paths, id, index)?)
}

fn landed_at(paths: &Paths, target: &str, expected_id: &str) -> Option<u64> {
    read_jsonl::<Receipt>(&paths.inbox_log(target), None)
        .into_iter()
        .filter(|r| r.id == expected_id && r.state == "landed")
        .map(|r| r.at)
        .max()
}

/// Release a private feedback snapshot only after the review is marked AND the target agent's
/// `inbox.log` confirms `state == "landed"` for `review-<id>-<index>`.
pub fn release_review_feedback(paths: &Paths, id: &str, index: usize) -> Result<(), String> {
    let _serial = journal_lock();
    let root = feedback_root(paths);
    let key = key_of(id, index);
    let dir = root.join(&key);
    if !dir.exists() {
        return Ok(());
    }
    let still_pending = dir.join("outgoing").exists()
        || review_entry(paths, id).is_some_and(|(_, item)| {
            !item
                .reviewed
                .as_deref()
                .is_some_and(|r| r.contains(&index))
        });
    if still_pending {
        return Err("Feedback is still pending. Retry the comment before releasing its media.".into());
    }
    let receipt = read_json::<ReviewFeedbackReceipt>(&dir.join("receipt.json"));
    let target = receipt.as_ref().map(target_of).unwrap_or(BOSS);
    let expected_id = format!("review-{key}");
    if landed_at(paths, target, &expected_id).is_none() {
        return Err(if target == BOSS {
            "Feedback has not landed with the boss. Keep the local handoff.".into()
        } else {
            format!("Feedback has not landed with {target}. Keep the local handoff.")
        });
    }
    retire(
        paths,
        &root,
        &dir,
        receipt.as_ref().and_then(|r| r.delivered_path.as_deref()),
    )
    .map_err(|e| e.message)
}

/// Auto-release direct-delivered snapshots whose target worker finished/ended after landing, and
/// reap any review-feedback snapshot (direct or boss fallback) past `ttl_ms` (default 7 days).
pub fn sweep_review_feedback(paths: &Paths, now: u64, ttl_ms: u64) -> Vec<String> {
    let _serial = journal_lock();
    let root = feedback_root(paths);
    sweep_review_feedback_locked(paths, &root, now, ttl_ms)
}

fn sweep_review_feedback_locked(paths: &Paths, root: &Path, now: u64, ttl_ms: u64) -> Vec<String> {
    let Ok(rd) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut notes = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let dir = entry.path();
        let receipt = read_json::<ReviewFeedbackReceipt>(&dir.join("receipt.json"));
        let ts = receipt.as_ref().map(|r| r.ts).unwrap_or_else(|| mtime_ms(&dir));
        let delivered = receipt.as_ref().and_then(|r| r.delivered_path.as_deref());

        if ttl_ms > 0 && ts > 0 && now.saturating_sub(ts) >= ttl_ms {
            if retire(paths, root, &dir, delivered).is_ok() {
                notes.push(format!("review-feedback: expired {name} (TTL)"));
            }
            continue;
        }

        if dir.join("outgoing").exists() {
            continue;
        }
        let Some(ref rc) = receipt else { continue };
        let target = target_of(rc);
        if target == BOSS {
            continue;
        }
        let expected_id = format!("review-{name}");
        let Some(landed) = landed_at(paths, target, &expected_id) else {
            continue;
        };
        let done_after_landing = match read_status(paths, target) {
            Some(st) => matches!(st.state, State::Done | State::Stopped) && st.updated > landed,
            None => !paths.agent(target).exists(),
        };
        if done_after_landing && retire(paths, root, &dir, delivered).is_ok() {
            notes.push(format!("review-feedback: auto-released {name} ({target} done)"));
        }
    }
    notes
}

/// Best-effort auto-release of older landed direct-delivery snapshots superseded by a new review
/// from the same source worker (matching title or filename).
pub fn release_superseded_for_review(paths: &Paths, new_item: &Review) {
    let _serial = journal_lock();
    let root = feedback_root(paths);
    let Ok(rd) = fs::read_dir(&root) else { return };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let dir = entry.path();
        if dir.join("outgoing").exists() {
            continue;
        }
        let Some(rc) = read_json::<ReviewFeedbackReceipt>(&dir.join("receipt.json")) else {
            continue;
        };
        let target = target_of(&rc);
        if target == BOSS || rc.source != new_item.source || rc.ts >= new_item.at {
            continue;
        }
        let matches_item = rc.title == new_item.title
            || new_item.files.iter().any(|f| f.name == rc.file_name);
        if !matches_item {
            continue;
        }
        if landed_at(paths, target, &format!("review-{name}")).is_some() {
            let _ = retire(paths, &root, &dir, rc.delivered_path.as_deref());
        }
    }
}

/// Remove orphaned `review-*` staged files in `media/` and `files/` older than `ttl_ms` that are
/// not referenced by any pending `inbox/` / `picked/` message or active `review-feedback/` receipt.
/// Runs hourly on both the dashboard host and remote nodes.
pub fn sweep_orphaned_delivery_files(paths: &Paths, now: u64, ttl_ms: u64) -> usize {
    if ttl_ms == 0 {
        return 0;
    }
    let mut candidates: Vec<(PathBuf, String)> = Vec::new();
    for dir in [paths.media_dir(), paths.files_dir()] {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let Ok(name) = entry.file_name().into_string() else { continue };
            if !name.starts_with("review-") {
                continue;
            }
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else { continue };
            if !meta.file_type().is_file() {
                continue;
            }
            let mt = mtime_ms(&p);
            if mt > 0 && now.saturating_sub(mt) >= ttl_ms {
                candidates.push((p, name));
            }
        }
    }
    if candidates.is_empty() {
        return 0;
    }

    let mut active: HashSet<String> = HashSet::new();
    // Active receipts on the host
    if let Ok(rd) = fs::read_dir(feedback_root(paths)) {
        for entry in rd.flatten() {
            let p = entry.path().join("receipt.json");
            if let Some(rc) = read_json::<ReviewFeedbackReceipt>(&p)
                && let Some(dp) = rc.delivered_path
                && let Some(base) = Path::new(&dp).file_name().and_then(|s| s.to_str())
            {
                active.insert(base.to_string());
            }
        }
    }
    // Pending inbox/picked messages on host or remote node
    if let Ok(rd) = fs::read_dir(paths.agents()) {
        for agent in rd.flatten() {
            for sub in ["inbox", "picked"] {
                let Ok(mrd) = fs::read_dir(agent.path().join(sub)) else { continue };
                for f in mrd.flatten() {
                    if let Ok(text) = fs::read_to_string(f.path()) {
                        for (_, name) in &candidates {
                            if text.contains(name.as_str()) {
                                active.insert(name.clone());
                            }
                        }
                    }
                }
            }
        }
    }

    let mut removed = 0;
    for (p, name) in candidates {
        if !active.contains(&name) && fs::remove_file(&p).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Hourly rate-limited wrapper around `sweep_orphaned_delivery_files` (for `perch remote sync`).
pub fn sweep_orphaned_now(paths: &Paths) -> usize {
    let stamp = paths.root.join(".review-sweep");
    let now = now_ms();
    let last = mtime_ms(&stamp);
    if last > 0 && now.saturating_sub(last) < 3_600_000 {
        return 0;
    }
    let n = sweep_orphaned_delivery_files(paths, now, feedback_ttl_ms());
    if paths.root.is_dir() {
        let _ = fs::write(&stamp, b"");
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_util::{append_jsonl, write_json};
    use crate::reviews::{add_review, pending_reviews};
    use crate::store::{is_valid_file_name, is_valid_media_name, message_files};
    use std::time::{Duration, SystemTime};
    use tempfile::tempdir;

    fn make_png(path: &Path) {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&[1u8; 64]);
        fs::write(path, bytes).unwrap();
    }

    fn make_mp4(path: &Path) {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&20u32.to_be_bytes());
        bytes.extend_from_slice(b"ftypisom");
        bytes.extend_from_slice(&[0u8; 8]);
        fs::write(path, bytes).unwrap();
    }

    fn write_worker_status(paths: &Paths, name: &str, state: State, pid: u32, updated: u64) {
        let st = Status {
            name: name.into(),
            role: Role::Worker,
            state,
            headline: "working".into(),
            milestones: vec!["one".into()],
            completed: 0,
            started: updated,
            updated,
            heartbeat: updated,
            pid,
            tmux: Some(name.into()),
            model: None,
            thinking: None,
            cost: 0.0,
            tokens: 0,
            context: None,
            ctx_tokens: None,
            ctx_window: None,
            ctx_limit: None,
            compacted: None,
            activity: vec![],
            activity_at: updated,
            pending: vec![],
            session_file: None,
            error: None,
            signal: None,
            tool: None,
            caps: None,
            where_dir: None,
            node: None,
            identity: None,
            offline: None,
            routine: None,
            archived: None,
            mail: None,
            background: None,
            subagent_cost: None,
        };
        write_json(&paths.status(name), &st).unwrap();
    }

    fn inbox_msgs(paths: &Paths, who: &str) -> Vec<Msg> {
        let dir = paths.inbox(who);
        message_files(&dir)
            .into_iter()
            .filter_map(|f| read_json::<Msg>(&dir.join(f)))
            .collect()
    }

    #[test]
    fn feedback_hardlink_cap_dedupe_conflict_and_landed_release() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("home"));
        fs::create_dir_all(&paths.root).unwrap();
        let png = tmp.path().join("still.png");
        make_png(&png);

        // Unknown source worker ("render-w" has no status/run.sh/node) -> boss fallback
        let item = add_review(&paths, "Render check", "How is lighting?", "render-w", &[&png, &png]).unwrap();

        // 1 GiB cap rejects without losing the review
        let full_dir = paths.review_feedback().join(".synthetic-full");
        fs::create_dir_all(&full_dir).unwrap();
        fs::set_permissions(paths.review_feedback(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&full_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let big = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(full_dir.join("media.mp4"))
            .unwrap();
        big.set_len(FEEDBACK_MAX_BYTES).unwrap();
        drop(big);

        let cap_err = queue_review_feedback(&paths, &item.id, 0, "Looks great").unwrap_err();
        assert_eq!(cap_err.status, 409);
        assert!(open_review_media(&paths, &item.id, 0).is_some());
        fs::remove_dir_all(&full_dir).unwrap();

        // Queue feedback for index 0 -> boss fallback
        let res1 = queue_review_feedback(&paths, &item.id, 0, "Brighten key light").unwrap();
        assert!(res1.fresh);
        assert!(!res1.delivered_direct);
        assert_eq!(message_files(&paths.inbox(BOSS)).len(), 1);
        assert!(message_files(&paths.inbox("render-w")).is_empty());
        let snap = paths
            .review_feedback()
            .join(format!("{}-0", item.id))
            .join("media.png");
        assert!(snap.exists());
        assert_eq!(fs::metadata(&snap).unwrap().mode() & 0o777, 0o600);

        // Idempotent retry with same comment does NOT duplicate boss inbox message
        let res2 = queue_review_feedback(&paths, &item.id, 0, "Brighten key light").unwrap();
        assert!(!res2.fresh);
        assert_eq!(message_files(&paths.inbox(BOSS)).len(), 1);

        // Different comment on same file returns 409
        let conflict = queue_review_feedback(&paths, &item.id, 0, "Different draft").unwrap_err();
        assert_eq!(conflict.status, 409);

        // Mark sibling 1 without feedback -> card retires, but snapshot 0 survives
        mark_without_feedback(&paths, &item.id, 1).unwrap();
        assert!(pending_reviews(&paths).is_empty());
        assert!(snap.exists());

        // Release refused before landed receipt
        assert!(release_review_feedback(&paths, &item.id, 0)
            .unwrap_err()
            .contains("has not landed"));
        assert!(snap.exists());

        // Write landed receipt -> release succeeds and removes snapshot
        append_jsonl(
            &paths.inbox_log(BOSS),
            &Receipt {
                id: format!("review-{}-0", item.id),
                state: "landed".into(),
                at: now_ms(),
                why: None,
            },
        )
        .unwrap();
        release_review_feedback(&paths, &item.id, 0).unwrap();
        assert!(!snap.exists());
    }

    #[test]
    fn direct_delivery_running_worker_image_and_video_with_boss_fyi() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("home"));
        fs::create_dir_all(&paths.root).unwrap();
        write_json(&paths.settings(), &serde_json::json!({ "userName": "Alice" })).unwrap();

        let png = tmp.path().join("hero.png");
        let mp4 = tmp.path().join("clip.mp4");
        make_png(&png);
        make_mp4(&mp4);

        // Running local worker (current test process PID is alive)
        let now = now_ms();
        write_worker_status(&paths, "render-w", State::Idle, std::process::id(), now);

        let item = add_review(&paths, "Hero pass", "Check both assets", "render-w", &[&png, &mp4]).unwrap();

        // 1) Image file -> staged in media/review-... and attached in Msg.images
        let comment = "Make the rim light 20% warmer\nand keep the background dark.\nExtra tail beyond eighty characters so truncation is exercised cleanly.";
        let res = queue_review_feedback(&paths, &item.id, 0, comment).unwrap();
        assert!(res.fresh && res.delivered_direct && !res.resumed && res.offline_node.is_none());

        let wmsgs = inbox_msgs(&paths, "render-w");
        assert_eq!(wmsgs.len(), 1);
        let m = &wmsgs[0];
        assert_eq!(m.id, format!("review-{}-0", item.id));
        assert_eq!(m.from, "user");
        assert_eq!(m.kind, MsgKind::Message);
        assert!(m.text.contains(comment), "verbatim comment missing: {}", m.text);
        assert!(m.text.contains("Hero pass") && m.text.contains("hero.png") && m.text.contains(&item.id));
        assert!(m.text.contains(&fs::canonicalize(&png).unwrap().to_string_lossy().to_string()));
        assert!(!m.text.contains("review-feedback"), "must not expose unreadable review-feedback path");
        assert!(m.text.contains("implement this feedback"));

        let imgs = m.images.as_ref().expect("inline image attached");
        assert_eq!(imgs.len(), 1);
        let img_p = Path::new(&imgs[0]);
        assert!(img_p.exists() && img_p.starts_with(paths.media_dir()));
        let img_base = img_p.file_name().unwrap().to_str().unwrap();
        assert!(img_base.starts_with("review-") && !is_valid_media_name(img_base));
        assert!(m.files.is_none());

        // Boss receives ONLY a one-line Notice FYI (never MsgKind::User)
        let bmsgs = inbox_msgs(&paths, BOSS);
        assert_eq!(bmsgs.len(), 1);
        assert_eq!(bmsgs[0].kind, MsgKind::Notice);
        assert_eq!(bmsgs[0].from, "perch");
        assert!(bmsgs[0].text.contains("review feedback from Alice for render-w delivered directly:"));
        assert!(bmsgs[0].text.contains("FYI only, no action needed"));
        assert!(!bmsgs[0].text.contains('\n'), "FYI must be one line: {}", bmsgs[0].text);

        // Idempotent retry does NOT duplicate worker msg or boss FYI
        let res_dup = queue_review_feedback(&paths, &item.id, 0, comment).unwrap();
        assert!(!res_dup.fresh);
        assert_eq!(inbox_msgs(&paths, "render-w").len(), 1);
        assert_eq!(inbox_msgs(&paths, BOSS).len(), 1);

        // 2) Non-image (mp4) -> staged in files/review-... and attached in Msg.files
        let res_mp4 = queue_review_feedback(&paths, &item.id, 1, "Trim 2s off the intro").unwrap();
        assert!(res_mp4.fresh && res_mp4.delivered_direct);
        let wmsgs = inbox_msgs(&paths, "render-w");
        assert_eq!(wmsgs.len(), 2);
        let m2 = wmsgs.iter().find(|x| x.id == format!("review-{}-1", item.id)).unwrap();
        assert!(m2.images.is_none());
        let files = m2.files.as_ref().expect("mp4 attached via files");
        assert_eq!(files.len(), 1);
        let fp = Path::new(&files[0]);
        assert!(fp.exists() && fp.starts_with(paths.files_dir()));
        let fbase = fp.file_name().unwrap().to_str().unwrap();
        assert!(fbase.starts_with("review-") && !is_valid_file_name(fbase));
    }

    #[test]
    fn ended_worker_auto_resumes_and_resume_failure_falls_back_to_boss() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("home"));
        fs::create_dir_all(&paths.root).unwrap();
        write_json(&paths.settings(), &serde_json::json!({ "userName": "Alice" })).unwrap();
        let png = tmp.path().join("frame.png");
        make_png(&png);

        // Ended worker -> auto-resume succeeds -> direct delivery + "(resumed)" FYI
        write_worker_status(&paths, "ended-w", State::Stopped, 0, now_ms());
        let item1 = add_review(&paths, "Look A", "Check", "ended-w", &[&png]).unwrap();
        let mut resumed_who = None;
        let r1 = queue_review_feedback_with_resumer(&paths, &item1.id, 0, "Sharpen edges", |_, name| {
            resumed_who = Some(name.to_string());
            LaunchResult::ok(Some(name.to_string()))
        })
        .unwrap();
        assert_eq!(resumed_who.as_deref(), Some("ended-w"));
        assert!(r1.fresh && r1.delivered_direct && r1.resumed);
        assert_eq!(inbox_msgs(&paths, "ended-w").len(), 1);
        let bmsgs = inbox_msgs(&paths, BOSS);
        assert_eq!(bmsgs.len(), 1);
        assert_eq!(bmsgs[0].kind, MsgKind::Notice);
        assert!(bmsgs[0].text.contains("(resumed)"));

        // Dead worker whose resume fails -> falls back to boss as MsgKind::User
        write_worker_status(&paths, "dead-w", State::Dead, 0, now_ms());
        let item2 = add_review(&paths, "Look B", "Check", "dead-w", &[&png]).unwrap();
        let r2 = queue_review_feedback_with_resumer(&paths, &item2.id, 0, "Fix shadows", |_, _| {
            LaunchResult::err("tmux session dead-w is busy")
        })
        .unwrap();
        assert!(r2.fresh && !r2.delivered_direct && !r2.resumed);
        assert!(inbox_msgs(&paths, "dead-w").is_empty());
        let bmsgs2 = inbox_msgs(&paths, BOSS);
        let fb = bmsgs2.iter().find(|m| m.id == format!("review-{}-0", item2.id)).unwrap();
        assert_eq!(fb.kind, MsgKind::User);
        assert!(fb.text.contains("Direct delivery fell back to you"));
        assert!(fb.text.contains("tmux session dead-w is busy"));
        assert!(fb.text.contains("Fix shadows"));
    }

    #[test]
    fn node_worker_online_kicks_and_offline_queues_directly() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("home"));
        fs::create_dir_all(&paths.root).unwrap();
        write_json(&paths.settings(), &serde_json::json!({ "userName": "Alice" })).unwrap();
        let png = tmp.path().join("shot.png");
        make_png(&png);

        let now = now_ms();
        // Online node worker
        write_json(&paths.agent_node("rem-w"), &AgentNodeRef { node: "laptop".into() }).unwrap();
        write_worker_status(&paths, "rem-w", State::Idle, 42, now);
        let mut live_agents = std::collections::BTreeMap::new();
        live_agents.insert("rem-w".into(), NodeAgentLiveness { running: true, tmux: true });
        write_json(
            &paths.node_live("laptop"),
            &NodeLive {
                state: NodeState::On,
                at: now,
                since: now,
                why: None,
                home: Some("/home/alice/.perch".into()),
                host: Some("laptop".into()),
                agents: Some(live_agents),
                sessions: Some(vec![]),
                hw: None,
            },
        )
        .unwrap();

        let item1 = add_review(&paths, "Remote review", "Check", "rem-w", &[&png]).unwrap();
        let r1 = queue_review_feedback(&paths, &item1.id, 0, "Zoom in 10%").unwrap();
        assert!(r1.delivered_direct && r1.offline_node.is_none());
        assert!(paths.node_dir().join("laptop.kick").exists(), "node sync kicked");
        let m1 = &inbox_msgs(&paths, "rem-w")[0];
        assert!(m1.text.contains("Original file path (on dashboard host):"));
        // Verify attachment path starts with `paths.media_dir()` so `nodes.rs` rsyncs & rewrites it.
        let img = &m1.images.as_ref().unwrap()[0];
        assert!(img.starts_with(&format!("{}/", paths.media_dir().display())));

        // Offline node worker -> queues directly without failing or calling resume
        write_json(
            &paths.node_live("laptop"),
            &NodeLive {
                state: NodeState::Off,
                at: now,
                since: now,
                why: Some("refused".into()),
                home: None,
                host: None,
                agents: None,
                sessions: None,
                hw: None,
            },
        )
        .unwrap();
        let item2 = add_review(&paths, "Remote review 2", "Check", "rem-w", &[&png]).unwrap();
        let r2 = queue_review_feedback_with_resumer(&paths, &item2.id, 0, "Flip horizontally", |_, _| {
            panic!("offline node worker must queue, not call resume")
        })
        .unwrap();
        assert!(r2.delivered_direct && r2.offline_node.as_deref() == Some("laptop"));
        assert_eq!(inbox_msgs(&paths, "rem-w").len(), 2);
        let bmsgs = inbox_msgs(&paths, BOSS);
        assert!(bmsgs.iter().any(|m| m.text.contains("queued, node laptop offline")));
    }

    #[test]
    fn release_auto_on_done_superseded_manual_and_ttl() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("home"));
        fs::create_dir_all(&paths.root).unwrap();
        let png = tmp.path().join("still.png");
        make_png(&png);

        let t0 = now_ms();
        write_worker_status(&paths, "w-auto", State::Working, std::process::id(), t0);

        // 1) Auto-release when worker finishes AFTER landing (never before!)
        let item1 = add_review(&paths, "Pass 1", "Check", "w-auto", &[&png]).unwrap();
        let r1 = queue_review_feedback(&paths, &item1.id, 0, "Tweak color").unwrap();
        let snap1 = paths.review_feedback().join(format!("{}-0", item1.id)).join("media.png");
        let link1 = PathBuf::from(r1.receipt.delivered_path.as_ref().unwrap());
        assert!(snap1.exists() && link1.exists());

        // Not landed yet -> sweep keeps it even if status became Done
        write_worker_status(&paths, "w-auto", State::Done, std::process::id(), t0 + 100);
        assert!(sweep_review_feedback(&paths, t0 + 200, FEEDBACK_TTL_MS).is_empty());
        assert!(snap1.exists() && link1.exists());

        // Landed at t0 + 500, status still updated at t0 + 100 (stale Done from before landing) -> keep!
        append_jsonl(
            &paths.inbox_log("w-auto"),
            &Receipt {
                id: format!("review-{}-0", item1.id),
                state: "landed".into(),
                at: t0 + 500,
                why: None,
            },
        )
        .unwrap();
        assert!(sweep_review_feedback(&paths, t0 + 600, FEEDBACK_TTL_MS).is_empty());
        assert!(snap1.exists() && link1.exists());

        // Worker finishes AFTER landing (updated = t0 + 800 > t0 + 500) -> auto-released!
        write_worker_status(&paths, "w-auto", State::Done, std::process::id(), t0 + 800);
        let swept = sweep_review_feedback(&paths, t0 + 900, FEEDBACK_TTL_MS);
        assert_eq!(swept.len(), 1);
        assert!(!snap1.exists() && !link1.exists());

        // 2) Auto-release when worker adds a newer review for the same item after landing
        write_worker_status(&paths, "w-auto", State::Working, std::process::id(), t0 + 1000);
        let item2 = add_review(&paths, "Pass 2", "Check", "w-auto", &[&png]).unwrap();
        let r2 = queue_review_feedback(&paths, &item2.id, 0, "Iterate again").unwrap();
        let snap2 = paths.review_feedback().join(format!("{}-0", item2.id)).join("media.png");
        let link2 = PathBuf::from(r2.receipt.delivered_path.as_ref().unwrap());
        append_jsonl(
            &paths.inbox_log("w-auto"),
            &Receipt {
                id: format!("review-{}-0", item2.id),
                state: "landed".into(),
                at: r2.receipt.ts + 10,
                why: None,
            },
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let _item2_next = add_review(&paths, "Pass 2", "Revised", "w-auto", &[&png]).unwrap();
        assert!(!snap2.exists() && !link2.exists(), "superseded review snapshot auto-released");

        // 3) Manual release works against worker's inbox.log too
        let item3 = add_review(&paths, "Pass 3", "Check", "w-auto", &[&png]).unwrap();
        let r3 = queue_review_feedback(&paths, &item3.id, 0, "Manual check").unwrap();
        let snap3 = paths.review_feedback().join(format!("{}-0", item3.id)).join("media.png");
        let link3 = PathBuf::from(r3.receipt.delivered_path.as_ref().unwrap());
        assert!(release_review_feedback(&paths, &item3.id, 0).unwrap_err().contains("w-auto"));
        append_jsonl(
            &paths.inbox_log("w-auto"),
            &Receipt {
                id: format!("review-{}-0", item3.id),
                state: "landed".into(),
                at: r3.receipt.ts + 10,
                why: None,
            },
        )
        .unwrap();
        release_review_feedback(&paths, &item3.id, 0).unwrap();
        assert!(!snap3.exists() && !link3.exists());

        // 4) 7-day TTL cleans up unreleased snapshots AND orphaned delivery files
        let item4 = add_review(&paths, "Pass 4", "Check", "w-auto", &[&png]).unwrap();
        let r4 = queue_review_feedback(&paths, &item4.id, 0, "Stale feedback").unwrap();
        let snap4 = paths.review_feedback().join(format!("{}-0", item4.id)).join("media.png");
        let link4 = PathBuf::from(r4.receipt.delivered_path.as_ref().unwrap());
        let future = r4.receipt.ts + FEEDBACK_TTL_MS + 1;
        let expired = sweep_review_feedback(&paths, future, FEEDBACK_TTL_MS);
        assert_eq!(expired.len(), 1);
        assert!(!snap4.exists() && !link4.exists());

        // Orphaned remote-node-style staged file older than TTL gets reaped
        let orphan = paths.media("review-deadbeef-0.png");
        fs::create_dir_all(paths.media_dir()).unwrap();
        fs::write(&orphan, b"old").unwrap();
        let old_time = SystemTime::UNIX_EPOCH + Duration::from_millis(t0.saturating_sub(FEEDBACK_TTL_MS + 10_000));
        OpenOptions::new().write(true).open(&orphan).unwrap().set_modified(old_time).unwrap();
        assert_eq!(sweep_orphaned_delivery_files(&paths, t0, FEEDBACK_TTL_MS), 1);
        assert!(!orphan.exists());
    }
}
