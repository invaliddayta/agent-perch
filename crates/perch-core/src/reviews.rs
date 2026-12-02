//! Explicit local review queue: magic-byte + GLB validation, `O_NOFOLLOW` private copies
//! (`0700`/`0600`), 12 slots / 6 files / 160 MiB cap, atomic slot publication, and durable per-file marking.

use crate::fs_util::{now_ms, random_hex, read_json};
use crate::paths::Paths;
use crate::store::{is_valid_name, is_valid_review_id};
use perch_types::*;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const REVIEW_MAX_BYTES: u64 = 160 * 1024 * 1024;
const GLB_MAX_BYTES: u64 = perch_glb::GLB_MAX_BYTES as u64;

pub fn valid_review_file(index: i64) -> bool {
    index >= 0 && (index as usize) < REVIEW_MAX_FILES
}

fn format_info(ext: &str) -> Option<(&'static str, &'static str)> {
    match ext {
        ".mp4" => Some(("video", "video/mp4")),
        ".mp3" => Some(("audio", "audio/mpeg")),
        ".wav" => Some(("audio", "audio/wav")),
        ".png" => Some(("image", "image/png")),
        ".jpg" | ".jpeg" => Some(("image", "image/jpeg")),
        ".webp" => Some(("image", "image/webp")),
        ".glb" => Some(("model", "model/gltf-binary")),
        _ => None,
    }
}

pub fn open_readonly_nofollow(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

pub fn has_supported_review_ext(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    format_info(&ext).is_some()
}

pub fn sync_path(path: &Path) -> io::Result<()> {
    open_readonly_nofollow(path)?.sync_all()
}

pub fn verify_signature(ext: &str, b: &[u8], size: u64) -> Result<(), String> {
    let ok = match ext {
        ".mp4" => {
            b.len() >= 16 && &b[4..8] == b"ftyp" && {
                let box_size = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as u64;
                let brand = &b[8..12];
                let valid_brand = matches!(brand, b"isom" | b"mp41" | b"mp42" | b"avc1" | b"M4V ")
                    || (brand.starts_with(b"iso") && matches!(brand[3], b'2'..=b'9'));
                box_size >= 16 && box_size <= size && valid_brand
            }
        }
        ".mp3" => {
            b.len() >= 10 && {
                let id3 = &b[0..3] == b"ID3" && (2..=4).contains(&b[3]) && b[6..10].iter().all(|&n| n < 128);
                let frame = b[0] == 255
                    && (b[1] & 0xe0) == 0xe0
                    && (b[1] & 0x18) != 8
                    && (b[1] & 6) != 0
                    && (b[2] >> 4) != 15
                    && (b[2] & 12) != 12;
                id3 || frame
            }
        }
        ".wav" => b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WAVE",
        ".png" => b.starts_with(b"\x89PNG\r\n\x1a\n"),
        ".jpg" | ".jpeg" => b.starts_with(&[0xff, 0xd8, 0xff]),
        ".webp" => {
            b.len() >= 16 && &b[0..4] == b"RIFF" && &b[8..15] == b"WEBPVP8" && matches!(b[15], b' ' | b'L' | b'X')
        }
        ".glb" => return perch_glb::parse_glb_prefix(b, size as usize).map(|_| ()).map_err(|e| e.0),
        _ => return Err("use MP4, MP3, WAV, PNG, JPEG, WebP or GLB.".into()),
    };
    if ok { Ok(()) } else { Err("content does not match its review format.".into()) }
}

fn sanitize_basename(path: &Path) -> String {
    let base = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    base.chars()
        .map(|c| {
            // Replace Unicode control / format characters (Cc / Cf)
            if c.is_control()
                || matches!(
                    c,
                    '\u{200B}'..='\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2060}'..='\u{206F}'
                        | '\u{FEFF}'
                )
            {
                '_'
            } else {
                c
            }
        })
        .take(180)
        .collect()
}

fn validate_staged_glb(path: &Path, expected_size: u64, index: usize) -> Result<(), String> {
    let fail = |msg: &str| format!("File {}: {msg}", index + 1);
    let mut f = open_readonly_nofollow(path).map_err(|_| fail("invalid GLB model."))?;
    let stat = f.metadata().map_err(|_| fail("invalid GLB model."))?;
    if !stat.file_type().is_file() || stat.len() != expected_size {
        return Err(fail("size mismatch"));
    }
    let mut data = vec![0u8; expected_size as usize];
    f.read_exact(&mut data).map_err(|_| fail("unexpected end of file"))?;
    perch_glb::parse_glb_prefix(&data[..20.min(data.len())], expected_size as usize)
        .and_then(|_| perch_glb::validate_glb_bytes(&data))
        .map(|_| ())
        .map_err(|e| fail(&e.0))
}

pub struct ReviewFileInput {
    pub file: File,
    pub name: String,
    pub source_path: Option<String>,
}

fn copy_asset_from_file(
    mut src: File,
    file_name: &Path,
    dst: &Path,
    budget: u64,
    index: usize,
) -> Result<ReviewAsset, String> {
    let fail = |msg: &dyn std::fmt::Display| format!("File {}: {msg}", index + 1);
    let ext = file_name
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    let Some((kind, mime)) = format_info(&ext) else {
        return Err(fail(&"use MP4, MP3, WAV, PNG, JPEG, WebP or GLB."));
    };
    let not_regular = "expected a non-empty regular file.";
    let stat = src.metadata().map_err(|_| fail(&not_regular))?;
    if !stat.file_type().is_file() || stat.len() < 1 {
        return Err(fail(&not_regular));
    }
    src.seek(SeekFrom::Start(0)).map_err(|_| fail(&"could not read file."))?;
    let size = stat.len();
    if size > budget {
        return Err("A review can contain at most 160 MiB total.".into());
    }
    if ext == ".glb" && size > GLB_MAX_BYTES {
        return Err(fail(&format!("GLB file exceeds the {} MiB limit.", GLB_MAX_BYTES / (1024 * 1024))));
    }
    let mut buf = vec![0u8; 64 * 1024];
    let head_len = (size as usize).min(64);
    let first = src.read(&mut buf[..head_len]).map_err(|_| fail(&"could not read file."))?;
    verify_signature(&ext, &buf[..first], size).map_err(|e| fail(&e))?;

    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dst)
        .map_err(|e| fail(&e))?;
    let mut copied: u64 = 0;
    let mut n = first;
    while n > 0 {
        out.write_all(&buf[..n]).map_err(|e| fail(&e))?;
        copied += n as u64;
        if copied == size {
            break;
        }
        let want = (buf.len() as u64).min(size - copied) as usize;
        n = src.read(&mut buf[..want]).map_err(|e| fail(&e))?;
    }
    drop(out);
    let changed = "changed while being copied.";
    let after = src.metadata().map_err(|_| fail(&changed))?;
    if copied != size
        || after.len() != size
        || after.mtime() != stat.mtime()
        || after.mtime_nsec() != stat.mtime_nsec()
    {
        return Err(fail(&changed));
    }
    if ext == ".glb" {
        validate_staged_glb(dst, size, index)?;
    }
    Ok(ReviewAsset { name: sanitize_basename(file_name), size, kind: kind.to_string(), mime: mime.to_string() })
}

fn valid_one_line(s: &str, max: usize) -> bool {
    let chars = s.chars().count();
    chars > 0
        && chars <= max
        && !s.chars().any(|c| c.is_control() || c == '\u{2028}' || c == '\u{2029}')
}

fn slot_dir(paths: &Paths, i: usize) -> PathBuf {
    paths.reviews().join(i.to_string())
}

fn media_path(dir: &Path, id: &str, index: usize) -> PathBuf {
    dir.join(format!("{id}-{index}"))
}

/// Add a review card atomically from already-opened files (used both directly by `add_review`
/// and by the host `jobd` broker receiving FDs from a sandboxed worker via `SCM_RIGHTS`).
pub fn add_review_from_files(
    paths: &Paths,
    title: &str,
    request: &str,
    source: &str,
    files: Vec<ReviewFileInput>,
) -> Result<Review, String> {
    add_review_from_files_with_id(paths, None, title, request, source, files)
}

fn add_review_from_files_with_id(
    paths: &Paths,
    fixed_id: Option<&str>,
    title: &str,
    request: &str,
    source: &str,
    files: Vec<ReviewFileInput>,
) -> Result<Review, String> {
    let title = title.trim();
    let request = request.trim();
    if !valid_one_line(title, 100) || !valid_one_line(request, 240) {
        return Err("Give a one-line title (1–100 chars) and request (1–240 chars).".into());
    }
    if !is_valid_name(source) {
        return Err("Source must be a worker name (lowercase letters, digits and dashes).".into());
    }
    if files.is_empty() || files.len() > REVIEW_MAX_FILES {
        return Err("Give 1 to 6 local media files.".into());
    }
    let root = paths.reviews();
    fs::create_dir_all(&root).map_err(|e| format!("review storage: {e}"))?;
    let _ = fs::set_permissions(&root, fs::Permissions::from_mode(0o700));
    let root_meta = fs::symlink_metadata(&root).map_err(|e| format!("review storage: {e}"))?;
    if !root_meta.file_type().is_dir() || (root_meta.mode() & 0o077) != 0 {
        return Err("Review storage must be a private directory.".into());
    }

    let slots: Vec<PathBuf> = (0..REVIEW_SLOTS).map(|i| slot_dir(paths, i)).filter(|d| !d.exists()).collect();
    if slots.is_empty() {
        return Err("Review queue is full (12 pending items).".into());
    }

    let stage = root.join(format!(".adding-{}", random_hex(8)));
    fs::create_dir(&stage).map_err(|e| format!("stage dir: {e}"))?;
    let _ = fs::set_permissions(&stage, fs::Permissions::from_mode(0o700));

    let res = (|| -> Result<Review, String> {
        let id = match fixed_id {
            Some(id) if is_valid_review_id(id) => id.to_string(),
            Some(_) => return Err("Invalid review id.".into()),
            None => random_hex(16),
        };
        let mut item = Review {
            id,
            title: title.to_string(),
            request: request.to_string(),
            source: source.to_string(),
            at: now_ms(),
            files: Vec::with_capacity(files.len()),
            reviewed: None,
        };
        let mut budget = REVIEW_MAX_BYTES;
        let mut sources: Vec<Option<String>> = Vec::with_capacity(files.len());
        for (i, input) in files.into_iter().enumerate() {
            let asset = copy_asset_from_file(input.file, Path::new(&input.name), &media_path(&stage, &item.id, i), budget, i)?;
            budget = budget.saturating_sub(asset.size);
            item.files.push(asset);
            sources.push(input.source_path);
        }
        let mut manifest = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(stage.join("item.json"))
            .map_err(|e| format!("write manifest: {e}"))?;
        let json = serde_json::to_vec(&item).map_err(|e| e.to_string())?;
        manifest.write_all(&json).map_err(|e| format!("write manifest: {e}"))?;
        drop(manifest);

        // Private sidecar mapping file index -> original host path (never exposed in /api/state).
        let mut src_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(stage.join("sources.json"))
            .map_err(|e| format!("write sources: {e}"))?;
        let src_json = serde_json::to_vec(&sources).map_err(|e| e.to_string())?;
        src_file.write_all(&src_json).map_err(|e| format!("write sources: {e}"))?;
        drop(src_file);

        for dir in &slots {
            match fs::rename(&stage, dir) {
                Ok(()) => return Ok(item),
                Err(e) if matches!(e.raw_os_error(), Some(libc::EEXIST | libc::ENOTEMPTY)) => continue,
                Err(e) => return Err(format!("publish review: {e}")),
            }
        }
        Err("Review queue is full (12 pending items).".into())
    })();

    if res.is_err() {
        let _ = fs::remove_dir_all(&stage);
    } else if let Ok(ref item) = res {
        crate::review_feedback::release_superseded_for_review(paths, item);
    }
    res
}

/// Add a review card atomically into the first free slot (`0..12`).
pub fn add_review(
    paths: &Paths,
    title: &str,
    request: &str,
    source: &str,
    files: &[&Path],
) -> Result<Review, String> {
    let title = title.trim();
    let request = request.trim();
    if !valid_one_line(title, 100) || !valid_one_line(request, 240) {
        return Err("Give a one-line title (1–100 chars) and request (1–240 chars).".into());
    }
    if !is_valid_name(source) {
        return Err("Source must be a worker name (lowercase letters, digits and dashes).".into());
    }
    if files.is_empty() || files.len() > REVIEW_MAX_FILES {
        return Err("Give 1 to 6 local media files.".into());
    }
    let mut opened = Vec::with_capacity(files.len());
    for (i, path) in files.iter().enumerate() {
        if !has_supported_review_ext(path) {
            return Err(format!("File {}: use MP4, MP3, WAV, PNG, JPEG, WebP or GLB.", i + 1));
        }
        let file = open_readonly_nofollow(path).map_err(|_| {
            format!("File {}: could not open a local file (symlinks are not accepted).", i + 1)
        })?;
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("file").to_string();
        let source_path = fs::canonicalize(path)
            .ok()
            .or_else(|| {
                if path.is_absolute() {
                    Some(path.to_path_buf())
                } else {
                    std::env::current_dir().ok().map(|d| d.join(path))
                }
            })
            .map(|p| p.to_string_lossy().into_owned());
        opened.push(ReviewFileInput { file, name, source_path });
    }
    add_review_from_files(paths, title, request, source, opened)
}

fn review_entries(paths: &Paths) -> Vec<(PathBuf, Review)> {
    let rd = fs::read_dir(paths.reviews()).into_iter().flatten().flatten();
    rd.filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let slot = name.parse::<usize>().ok().filter(|i| i.to_string() == name && *i < REVIEW_SLOTS)?;
            let dir = slot_dir(paths, slot);
            let item = read_json::<Review>(&dir.join("item.json")).filter(|i| is_valid_review_id(&i.id))?;
            Some((dir, item))
        })
        .collect()
}

pub fn pending_reviews(paths: &Paths) -> Vec<Review> {
    let mut items: Vec<Review> = review_entries(paths)
        .into_iter()
        .map(|(_, item)| item)
        .filter(|item| {
            let reviewed = item.reviewed.as_deref().unwrap_or(&[]);
            (0..item.files.len()).any(|i| !reviewed.contains(&i))
        })
        .collect();
    items.sort_by_key(|i| std::cmp::Reverse(i.at));
    items
}

pub fn review_entry(paths: &Paths, id: &str) -> Option<(PathBuf, Review)> {
    review_entries(paths).into_iter().find(|(_, item)| item.id == id)
}

/// List staged pending reviews on a remote node as `(slot, review_id)`.
pub fn node_pending_reviews(paths: &Paths) -> Vec<(usize, String)> {
    let rd = fs::read_dir(paths.reviews()).into_iter().flatten().flatten();
    let mut out: Vec<(usize, String)> = rd
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let slot = name.parse::<usize>().ok().filter(|i| i.to_string() == name && *i < REVIEW_SLOTS)?;
            let dir = slot_dir(paths, slot);
            let item = read_json::<Review>(&dir.join("item.json")).filter(|i| is_valid_review_id(&i.id))?;
            Some((slot, item.id))
        })
        .collect();
    out.sort_by_key(|(slot, _)| *slot);
    out
}

/// Remove staged review slots on a remote node once acknowledged by the orchestrator.
pub fn node_ack_reviews(paths: &Paths, acked_ids: &std::collections::HashSet<String>) {
    if acked_ids.is_empty() {
        return;
    }
    for (dir, item) in review_entries(paths) {
        if acked_ids.contains(&item.id) {
            let removed = paths.reviews().join(format!(".synced-{}", item.id));
            if fs::rename(&dir, &removed).is_ok() {
                let _ = fs::remove_dir_all(&removed);
            } else {
                let _ = fs::remove_dir_all(&dir);
            }
        }
    }
}

/// Re-validate and ingest a review directory rsynced from a remote node into the orchestrator's
/// review queue. Preserves the review ID for idempotent dedup, enforces source ownership against
/// `allowed_sources` (the node's mirrored agents), and re-runs every magic-byte / GLB / size check.
pub fn ingest_staged_node_review(
    paths: &Paths,
    stage_dir: &Path,
    allowed_sources: &[String],
) -> Result<Review, String> {
    let item = read_json::<Review>(&stage_dir.join("item.json"))
        .filter(|i| is_valid_review_id(&i.id))
        .ok_or_else(|| "staged node review missing valid item.json".to_string())?;
    if !allowed_sources.iter().any(|a| a == &item.source) {
        return Err(format!("node review source {:?} is not an agent on this node", item.source));
    }
    if let Some((_, existing)) = review_entry(paths, &item.id) {
        return Ok(existing);
    }
    if item.files.is_empty() || item.files.len() > REVIEW_MAX_FILES {
        return Err("Give 1 to 6 local media files.".into());
    }
    let sources: Vec<Option<String>> = read_json(&stage_dir.join("sources.json")).unwrap_or_default();
    let mut inputs = Vec::with_capacity(item.files.len());
    for (i, asset) in item.files.iter().enumerate() {
        let path = media_path(stage_dir, &item.id, i);
        let file = open_readonly_nofollow(&path)
            .map_err(|e| format!("File {}: missing staged media ({e})", i + 1))?;
        let source_path = sources.get(i).cloned().flatten();
        inputs.push(ReviewFileInput { file, name: asset.name.clone(), source_path });
    }
    add_review_from_files_with_id(paths, Some(&item.id), &item.title, &item.request, &item.source, inputs)
}

/// Durably mark a single file in a review as reviewed; retire the card atomically once all files are reviewed.
pub fn mark_reviewed(paths: &Paths, id: &str, index: usize) -> io::Result<()> {
    let Some((dir, item)) = review_entry(paths, id) else {
        return Ok(());
    };
    if index >= item.files.len() {
        return Ok(());
    }
    let mut reviewed = item.reviewed.clone().unwrap_or_default();
    if reviewed.contains(&index) {
        return Ok(());
    }
    reviewed.push(index);
    let updated = Review { reviewed: Some(reviewed.clone()), ..item.clone() };
    let tmp = dir.join(format!(".reviewed-{}", random_hex(8)));
    let write_res = (|| -> io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        let bytes = serde_json::to_vec(&updated).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, dir.join("item.json"))?;
        sync_path(&dir)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
        return write_res;
    }

    if reviewed.len() == item.files.len() {
        let removed = paths.reviews().join(format!(".reviewed-{id}"));
        if fs::rename(&dir, &removed).is_ok() {
            let _ = sync_path(&paths.reviews());
            let _ = fs::remove_dir_all(&removed);
        }
    }
    Ok(())
}

pub struct OpenedReviewMedia {
    pub file: File,
    pub asset: ReviewAsset,
    pub path: PathBuf,
    pub item: Review,
    pub source_path: Option<String>,
}

/// Open a pending review file using `O_NOFOLLOW` and verify inode regular-file + exact size match.
pub fn open_review_media(paths: &Paths, id: &str, index: usize) -> Option<OpenedReviewMedia> {
    let (dir, item) = review_entry(paths, id)?;
    let asset = item.files.get(index)?.clone();
    if item.reviewed.as_deref().is_some_and(|r| r.contains(&index)) {
        return None;
    }
    let sources: Vec<Option<String>> = read_json(&dir.join("sources.json")).unwrap_or_default();
    let source_path = sources.get(index).cloned().flatten();
    let path = fs::canonicalize(&dir).unwrap_or(dir).join(format!("{id}-{index}"));
    let file = open_readonly_nofollow(&path).ok()?;
    let stat = file.metadata().ok()?;
    (stat.file_type().is_file() && stat.len() == asset.size)
        .then_some(OpenedReviewMedia { file, asset, path, item, source_path })
}

#[cfg(test)]
mod tests {
    use super::*;
    use perch_glb::{GLB_CHUNK_BIN, GLB_CHUNK_JSON, GLB_MAGIC, GLB_VERSION};
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    fn make_png(path: &Path) {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&[0u8; 32]);
        fs::write(path, bytes).unwrap();
    }

    fn make_wav(path: &Path) {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&36u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(&[0u8; 20]);
        fs::write(path, bytes).unwrap();
    }

    fn make_mp4(path: &Path) {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&20u32.to_be_bytes());
        bytes.extend_from_slice(b"ftypisom");
        bytes.extend_from_slice(&[0u8; 8]);
        fs::write(path, bytes).unwrap();
    }

    fn make_valid_glb(path: &Path) {
        // Minimal valid glTF 2.0 triangle (3 VEC3 float positions = 36 bytes)
        let mut bin = Vec::new();
        for f in [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0] {
            bin.extend_from_slice(&f.to_le_bytes());
        }
        let json_val = serde_json::json!({
            "asset": { "version": "2.0" },
            "scene": 0,
            "scenes": [{ "nodes": [0] }],
            "nodes": [{ "mesh": 0 }],
            "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 } }] }],
            "accessors": [{
                "bufferView": 0,
                "componentType": 5126,
                "count": 3,
                "type": "VEC3"
            }],
            "bufferViews": [{
                "buffer": 0,
                "byteOffset": 0,
                "byteLength": bin.len()
            }],
            "buffers": [{ "byteLength": bin.len() }]
        });
        let mut json = serde_json::to_vec(&json_val).unwrap();
        while !json.len().is_multiple_of(4) {
            json.push(b' ');
        }
        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let total = 12 + 8 + json.len() + 8 + bin.len();
        let mut glb = Vec::with_capacity(total);
        glb.extend_from_slice(&GLB_MAGIC.to_le_bytes());
        glb.extend_from_slice(&GLB_VERSION.to_le_bytes());
        glb.extend_from_slice(&(total as u32).to_le_bytes());
        glb.extend_from_slice(&(json.len() as u32).to_le_bytes());
        glb.extend_from_slice(&GLB_CHUNK_JSON.to_le_bytes());
        glb.extend_from_slice(&json);
        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(&GLB_CHUNK_BIN.to_le_bytes());
        glb.extend_from_slice(&bin);
        fs::write(path, glb).unwrap();
    }

    #[test]
    fn reviews_ingest_refusals_permissions_slots_and_glb() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("home"));
        let media = tmp.path().join("src");
        fs::create_dir_all(&media).unwrap();
        let mp4 = media.join("clip.mp4");
        let wav = media.join("sound.wav");
        let png = media.join("still.png");
        let glb = media.join("part.glb");
        let bad_html = media.join("bad.html");
        let disguised = media.join("bad.mp4");
        let bad_glb = media.join("bad.glb");
        let link = media.join("link.mp4");
        make_mp4(&mp4);
        make_wav(&wav);
        make_png(&png);
        make_valid_glb(&glb);
        fs::write(&bad_html, b"<script>alert(1)</script>").unwrap();
        fs::write(&disguised, b"<script>alert(1)</script>").unwrap();
        fs::write(&bad_glb, b"glTF\x02\x00\x00\x00bad").unwrap();
        symlink(&mp4, &link).unwrap();

        assert!(add_review(&paths, "T", "R", "w1", &[&mp4, &bad_html])
            .unwrap_err()
            .contains("use MP4"));
        assert!(add_review(&paths, "T", "R", "w1", &[&disguised])
            .unwrap_err()
            .contains("does not match"));
        assert!(add_review(&paths, "T", "R", "w1", &[&bad_glb]).is_err());
        assert!(add_review(&paths, "T", "R", "w1", &[&link])
            .unwrap_err()
            .contains("symlinks"));
        assert!(add_review(&paths, "T", "Line1\nLine2", "w1", &[&mp4])
            .unwrap_err()
            .contains("one-line"));
        let seven: Vec<&Path> = vec![png.as_path(); 7];
        assert!(add_review(&paths, "T", "R", "w1", &seven)
            .unwrap_err()
            .contains("1 to 6"));

        // Valid add including GLB
        let item = add_review(&paths, "Check model", "Look good?", "w1", &[&mp4, &wav, &png, &glb]).unwrap();
        assert_eq!(item.files.len(), 4);
        assert_eq!(item.files[3].kind, "model");
        assert_eq!(item.files[3].mime, "model/gltf-binary");
        assert_eq!(fs::metadata(paths.reviews()).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(paths.reviews().join("0")).unwrap().mode() & 0o777, 0o700);
        assert_eq!(
            fs::metadata(paths.reviews().join("0").join("item.json")).unwrap().mode() & 0o777,
            0o600
        );

        // Mark files reviewed one by one; card retires when all reviewed
        for i in 0..4 {
            assert!(open_review_media(&paths, &item.id, i).is_some());
            mark_reviewed(&paths, &item.id, i).unwrap();
            assert!(open_review_media(&paths, &item.id, i).is_none());
        }
        assert!(pending_reviews(&paths).is_empty());

        // Fill all 12 slots -> 13th refused
        for _ in 0..12 {
            add_review(&paths, "Title", "Req", "w1", &[&png]).unwrap();
        }
        assert!(add_review(&paths, "Title", "Req", "w1", &[&png])
            .unwrap_err()
            .contains("queue is full"));
    }

    #[test]
    fn node_review_sync_roundtrip_dedup_and_spoof_refusal() {
        let node_tmp = tempdir().unwrap();
        let host_tmp = tempdir().unwrap();
        let node_paths = Paths::new(node_tmp.path());
        let host_paths = Paths::new(host_tmp.path());
        let png = node_tmp.path().join("chart.png");
        fs::write(&png, b"\x89PNG\r\n\x1a\n12345678").unwrap();

        let created = add_review(&node_paths, "Node chart", "Approve?", "mac-w1", &[&png]).unwrap();
        let pending = node_pending_reviews(&node_paths);
        assert_eq!(pending, vec![(0, created.id.clone())]);

        let stage = node_paths.reviews().join("0");
        // Reject source not belonging to this node.
        assert!(ingest_staged_node_review(&host_paths, &stage, &["other-w".into()]).is_err());

        // Valid ingest preserves ID, source, and source_path.
        let got = ingest_staged_node_review(&host_paths, &stage, &["mac-w1".into()]).unwrap();
        assert_eq!(got.id, created.id);
        assert_eq!(got.source, "mac-w1");
        let opened = open_review_media(&host_paths, &got.id, 0).unwrap();
        assert_eq!(opened.source_path.as_deref(), Some(png.to_string_lossy().as_ref()));

        // Re-ingesting the same ID is idempotent (no duplicate slot).
        let got2 = ingest_staged_node_review(&host_paths, &stage, &["mac-w1".into()]).unwrap();
        assert_eq!(got2.id, created.id);
        assert_eq!(pending_reviews(&host_paths).len(), 1);

        // Ack clears the staged slot on the node.
        let mut ack = std::collections::HashSet::new();
        ack.insert(created.id);
        node_ack_reviews(&node_paths, &ack);
        assert!(node_pending_reviews(&node_paths).is_empty());
    }
}
