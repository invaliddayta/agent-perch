//! High-level store operations: validation, settings/models, inbox/picked/receipts,
//! status/liveness, questions, chat, media/files.

use crate::fs_util::*;
use crate::paths::{pi_dir, Paths};
use base64::Engine as _;
use perch_types::*;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

pub fn is_valid_name(name: &str) -> bool {
    crate::re!(r"^[a-z0-9][a-z0-9-]{0,39}$").is_match(name)
}

pub fn is_valid_media_name(name: &str) -> bool {
    crate::re!(r"^[a-z0-9]+\.(png|jpg|webp|gif)$").is_match(name)
}

pub fn is_valid_file_name(name: &str) -> bool {
    crate::re!(r"^f[a-z0-9]{8,}-[\p{L}\p{N}._+-]{1,120}$").is_match(name)
}

pub fn is_valid_question_id(id: &str) -> bool {
    crate::re!(r"^[A-Za-z0-9_-]{1,64}$").is_match(id)
}

pub fn is_valid_review_id(id: &str) -> bool {
    crate::re!(r"^[a-f0-9]{32}$").is_match(id)
}

pub fn image_ext_for_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        _ => None,
    }
}

pub fn image_mime_for_path(path: &str) -> Option<&'static str> {
    let ext = path.rsplit('.').next()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

pub fn image_note(images: &[String]) -> String {
    match images.len() {
        0 => String::new(),
        1 => format!("\n[image attached: {}]", images[0]),
        n => format!("\n[{n} images attached: {}]", images.join(", ")),
    }
}

pub fn save_image(paths: &Paths, data: &[u8], mime: &str) -> io::Result<String> {
    let ext = image_ext_for_mime(mime).unwrap_or("png");
    let name = format!("{}.{ext}", gen_id("i"));
    fs::create_dir_all(paths.media_dir())?;
    fs::write(paths.media(&name), data)?;
    Ok(name)
}

pub fn image_content_b64(path: &Path) -> Option<(String, &'static str)> {
    let mime = image_mime_for_path(path.to_str()?)?;
    let bytes = fs::read(path).ok()?;
    Some((base64::engine::general_purpose::STANDARD.encode(bytes), mime))
}

pub fn upload_max() -> u64 {
    parse_size(&std::env::var("PERCH_UPLOAD_MAX").unwrap_or_default(), 200 << 20)
}

/// `"200M"`, `"2GiB"`, `"1.5 G"`, `"4096"` -> bytes; anything else -> `default`.
pub fn parse_size(raw: &str, default: u64) -> u64 {
    let Some(caps) = crate::re!(r"(?i)^(\d+(?:\.\d+)?)\s*([KMG]?)i?B?$").captures(raw.trim()) else {
        return default;
    };
    let num: f64 = caps[1].parse().unwrap_or(0.0);
    let pow = match caps[2].to_ascii_uppercase().as_str() {
        "K" => 1,
        "M" => 2,
        "G" => 3,
        _ => 0,
    };
    (num * 1024f64.powi(pow)).round() as u64
}

pub fn safe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let mut s = String::with_capacity(base.len());
    let mut prev_underscore = false;
    for ch in base.chars() {
        let mapped = if ch.is_whitespace() {
            '_'
        } else if ch.is_alphanumeric() || matches!(ch, '.' | '_' | '+' | '-') {
            ch
        } else {
            '_'
        };
        if mapped == '_' {
            if !prev_underscore {
                s.push('_');
                prev_underscore = true;
            }
        } else {
            s.push(mapped);
            prev_underscore = false;
        }
    }
    let s = s.trim_start_matches('.');
    if s.is_empty() {
        return "file".to_string();
    }
    if s.chars().count() <= 120 {
        return s.to_string();
    }
    let ext = match s.rfind('.') {
        Some(i) if i > 0 && s[i..].chars().count() <= 12 => &s[i..],
        _ => "",
    };
    let prefix: String = s.chars().take(120 - ext.chars().count()).collect();
    format!("{prefix}{ext}")
}

pub fn original_name(stored: &str) -> &str {
    crate::re!(r"^f[a-z0-9]+-").find(stored).map_or(stored, |m| &stored[m.end()..])
}

pub fn new_file_path(paths: &Paths, name: &str) -> io::Result<PathBuf> {
    let dir = paths.files_dir();
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    Ok(dir.join(format!("{}-{}", gen_id("f"), safe_name(name))))
}

pub fn file_type(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "md" => "text/markdown",
        "txt" => "text/plain",
        "csv" => "text/csv",
        "json" => "application/json",
        "html" => "text/html",
        "xml" => "application/xml",
        "yaml" | "yml" => "application/yaml",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "7z" => "application/x-7z-compressed",
        "eml" => "message/rfc822",
        "ics" => "text/calendar",
        "vcf" => "text/vcard",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "ogg" => "audio/ogg",
        "opus" => "audio/opus",
        "flac" => "audio/flac",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "heic" => "image/heic",
        _ => "application/octet-stream",
    }
}

pub fn human_size(bytes: u64) -> String {
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let (mut n, mut i) = (bytes as f64 / 1000.0, 0);
    while n >= 1000.0 && i < 2 {
        n /= 1000.0;
        i += 1;
    }
    let unit = ["kB", "MB", "GB"][i];
    if n < 10.0 {
        format!("{n:.1} {unit}")
    } else {
        format!("{} {unit}", n.round() as u64)
    }
}

pub fn file_note(files: &[String]) -> String {
    files
        .iter()
        .map(|f| {
            let size = fs::metadata(f).map_or("?".to_string(), |m| human_size(m.len()));
            format!("\n[file attached: {f} ({}, {size})]", file_type(f))
        })
        .collect()
}

pub fn keep_file(paths: &Paths, path: &str) -> Result<(PathBuf, ChatFile), String> {
    if !path.starts_with('/') {
        return Err(format!("{path}: give an absolute path"));
    }
    let meta = fs::metadata(path).map_err(|_| format!("{path}: no such file"))?;
    if !meta.is_file() {
        return Err(format!("{path}: not a regular file"));
    }
    let limit = upload_max();
    if meta.len() > limit {
        return Err(format!(
            "{path}: {} is over the limit of {}",
            human_size(meta.len()),
            human_size(limit)
        ));
    }
    let p = Path::new(path);
    let name = p
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("{path}: invalid filename"))?;
    let size = meta.len();
    if p.parent() == Some(paths.files_dir().as_path()) && is_valid_file_name(name) {
        return Ok((p.to_path_buf(), ChatFile { name: name.to_string(), size }));
    }
    let err = |e: io::Error| format!("{path}: {e}");
    let to = new_file_path(paths, name).map_err(err)?;
    fs::copy(p, &to).map_err(err)?;
    fs::set_permissions(&to, fs::Permissions::from_mode(0o600)).map_err(err)?;
    let name = to.file_name().and_then(|s| s.to_str()).unwrap_or(name).to_string();
    Ok((to, ChatFile { name, size }))
}

pub fn default_settings() -> Settings {
    Settings {
        stt: Some(SttSettings { keep_audio: false }),
        telemetry: Some(TelemetrySettings { keep: true }),
        boss: ModelChoice::default(),
        worker: ModelChoice::default(),
        worker_models: Vec::new(),
        user_name: String::new(),
        force_host_identity: false,
        job_broker: false,
        stall_alert_minutes: None,
        schedule_grace_sec: None,
    }
}

pub fn account_name() -> String {
    let login = std::env::var("USER").unwrap_or_default();
    let passwd = fs::read_to_string("/etc/passwd").unwrap_or_default();
    let gecos = passwd
        .lines()
        .find(|l| l.starts_with(&format!("{login}:")))
        .and_then(|l| l.split(':').nth(4)?.split(',').next()?.split_whitespace().next());
    if let Some(first) = gecos {
        return first.to_string();
    }
    let mut chars = login.chars();
    match chars.next() {
        Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
        None => "the user".to_string(),
    }
}

pub fn user_name(settings: &Settings) -> String {
    match settings.user_name.trim() {
        "" => account_name(),
        name => name.to_string(),
    }
}

pub fn pi_enabled_models() -> Vec<WorkerModel> {
    let val: serde_json::Value = read_json(&pi_dir().join("settings.json")).unwrap_or_default();
    let levels = val.get("modelThinkingLevels").and_then(|v| v.as_object());
    let Some(arr) = val.get("enabledModels").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| item.as_str())
        .filter(|e| e.contains('/') && !e.contains('*') && !e.contains('?'))
        .map(|e| {
            let (model, level) = match e.rfind(':') {
                Some(i) if i > 0 && LEVELS.contains(&&e[i + 1..]) => (&e[..i], &e[i + 1..]),
                _ => (e, ""),
            };
            let thinking = match level {
                "" => levels.and_then(|m| m.get(model)?.as_str()).unwrap_or(""),
                level => level,
            };
            WorkerModel { model: model.to_string(), thinking: thinking.to_string(), note: None }
        })
        .collect()
}

pub fn load_settings(paths: &Paths) -> Settings {
    let obj = read_json::<serde_json::Value>(&paths.settings())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut s = default_settings();
    if let Some(stt) = obj.get("stt").filter(|v| v.is_object()) {
        let keep_audio = stt.get("keepAudio").and_then(|v| v.as_bool()).unwrap_or(false);
        s.stt = Some(SttSettings { keep_audio });
    }
    if let Some(tel) = obj.get("telemetry").filter(|v| v.is_object()) {
        let keep = tel.get("keep").and_then(|v| v.as_bool()).unwrap_or(true);
        s.telemetry = Some(TelemetrySettings { keep });
    }
    let choice = |key| serde_json::from_value::<ModelChoice>(obj.get(key)?.clone()).ok();
    s.boss = choice("boss").unwrap_or(s.boss);
    s.worker = choice("worker").unwrap_or(s.worker);
    s.worker_models = match obj.get("workerModels").and_then(|v| v.as_array()) {
        Some(wm) => wm
            .iter()
            .filter_map(|v| serde_json::from_value::<WorkerModel>(v.clone()).ok())
            .filter(|m| !m.model.is_empty())
            .collect(),
        None => pi_enabled_models(),
    };
    let text = |key| Some(obj.get(key)?.as_str()?.to_string());
    s.user_name = text("userName").unwrap_or(s.user_name);
    s.job_broker = obj.get("jobBroker").and_then(|v| v.as_bool()).unwrap_or(false);
    s.force_host_identity = obj
        .get("forceHostIdentity")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    s.stall_alert_minutes = obj.get("stallAlertMinutes").and_then(|v| v.as_u64());
    s.schedule_grace_sec = obj.get("scheduleGraceSec").and_then(|v| v.as_u64());
    s
}

pub const DEFAULT_STALL_ALERT_MINUTES: u64 = 20;

/// Effective stall alert threshold in minutes (0 = disabled).
pub fn stall_alert_minutes(s: &Settings) -> u64 {
    s.stall_alert_minutes.unwrap_or(DEFAULT_STALL_ALERT_MINUTES)
}

pub fn load_guidance(paths: &Paths) -> String {
    let text = read_text(&paths.guidance()).unwrap_or_default();
    if !text.trim().is_empty() {
        return text.trim().to_string();
    }
    let user = user_name(&load_settings(paths));
    format!(
        "Decide almost everything yourself and keep the workers moving. Ask {user} when you think a call is theirs to make, \
         mostly taste and direction. If {user} is unhappy with something later, they will tell you and you iterate."
    )
}

pub fn worker_menu(s: &Settings) -> String {
    let mut rows = s.worker_models.clone();
    if !s.worker.model.is_empty() && !rows.iter().any(|m| m.model == s.worker.model) {
        let model = s.worker.model.clone();
        rows.insert(0, WorkerModel { model, thinking: String::new(), note: None });
    }
    let mut lines = Vec::new();
    for m in &rows {
        let th = [m.thinking.as_str(), s.worker.thinking.as_str(), "auto"]
            .into_iter()
            .find(|t| !t.is_empty())
            .unwrap();
        let def = if m.model == s.worker.model { " · the default" } else { "" };
        lines.push(format!("- {} · thinking {th}{def}", m.model));
        let note = m.note.as_deref().unwrap_or("");
        for l in note.lines().map(str::trim).filter(|l| !l.is_empty()) {
            lines.push(format!("  {l}"));
        }
    }
    lines.join("\n")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChosenModel {
    pub model: String,
    pub thinking: String,
    pub note: Option<String>,
}

pub fn worker_choice(
    s: &Settings,
    req_model: Option<&str>,
    req_thinking: Option<&str>,
    available: Option<&[AvailableModel]>,
) -> Result<ChosenModel, String> {
    let want = req_model.map(str::trim).unwrap_or("");
    let model = if want.is_empty() { s.worker.model.clone() } else { want.to_string() };
    let avail = available.filter(|a| !a.is_empty());
    let known = avail.and_then(|a| a.iter().find(|m| m.id == model));
    if !want.is_empty()
        && avail.is_some()
        && known.is_none()
        && !s.worker_models.iter().any(|m| m.model == want)
    {
        return Err(format!(
            "unknown model \"{want}\". Choose from the catalogue:\n{}\n(or another model pi has, as provider/id, if the user asked for it)",
            worker_menu(s)
        ));
    }
    let levels = known.map(|m| &m.thinking);
    let explicit = req_thinking.map(str::trim).unwrap_or("");
    if !explicit.is_empty() {
        if !LEVELS.contains(&explicit) {
            return Err(format!("thinking must be one of: {}", LEVELS.join(", ")));
        }
        if let Some(ls) = levels
            && !ls.iter().any(|l| l == explicit)
        {
            return Err(format!(
                "{model} has thinking levels {}; \"{explicit}\" is not one of them",
                ls.join(", ")
            ));
        }
        return Ok(ChosenModel { model, thinking: explicit.to_string(), note: None });
    }
    let menu = s.worker_models.iter().find(|m| m.model == model).map_or("", |m| &m.thinking);
    let thinking = if menu.is_empty() { s.worker.thinking.clone() } else { menu.to_string() };
    let Some(ls) = levels.filter(|ls| !thinking.is_empty() && !ls.contains(&thinking)) else {
        return Ok(ChosenModel { model, thinking, note: None });
    };
    let want_idx = LEVELS.iter().position(|&l| l == thinking).unwrap_or(0);
    let fit = ls
        .iter().rfind(|l| LEVELS.iter().position(|&x| x == l.as_str()).unwrap_or(99) <= want_idx)
        .or_else(|| ls.last())
        .cloned()
        .unwrap_or_default();
    let note = Some(format!("{model} has no \"{thinking}\" thinking; using {fit}"));
    Ok(ChosenModel { model, thinking: fit, note })
}

/// Sorted names of the `*.json` files in `dir` (none if it is missing).
fn dir_names(dir: &Path, keep: impl Fn(&str) -> bool) -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| keep(n))
        .collect();
    out.sort();
    out
}

pub fn message_files(dir: &Path) -> Vec<String> {
    dir_names(dir, |n| n.ends_with(".json"))
}

pub fn send_msg(paths: &Paths, to: &str, mut msg: Msg) -> io::Result<Msg> {
    if msg.id.is_empty() {
        msg.id = gen_id("m");
    }
    if msg.ts == 0 {
        msg.ts = now_ms();
    }
    let dir = paths.inbox(to);
    fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!(".out-{}.tmp", msg.id));
    let data = serde_json::to_string(&msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    fs::write(&tmp, data)?;
    fs::rename(&tmp, dir.join(format!("{}-{}.json", msg.ts, msg.id)))?;
    Ok(msg)
}

pub fn pending_ends(dirs: &[PathBuf]) -> Vec<(PathBuf, Msg)> {
    let files = dirs.iter().flat_map(|d| message_files(d).into_iter().map(|f| d.join(f)));
    files
        .filter_map(|file| Some((read_json::<Msg>(&file)?, file)))
        .filter(|(msg, _)| msg.kind == MsgKind::End && !msg.id.is_empty())
        .map(|(msg, file)| (file, msg))
        .collect()
}

/// Drop the end/stop messages left in `name`'s inbox for a pi that is gone (an `end` sent to an
/// already-ended worker): a resumed pi would otherwise end or stop at once. Returns how many.
pub fn drop_stale_controls(paths: &Paths, name: &str) -> usize {
    let dir = paths.inbox(name);
    let stale: Vec<(PathBuf, Msg)> = message_files(&dir)
        .into_iter()
        .filter_map(|f| Some((dir.join(&f), read_json::<Msg>(&dir.join(&f))?)))
        .filter(|(_, m)| matches!(m.kind, MsgKind::End | MsgKind::Stop) && !m.id.is_empty())
        .collect();
    for (file, msg) in &stale {
        write_receipt(paths, name, &msg.id, "dropped", Some("its pi was already gone; meant for that run".into()));
        let _ = fs::remove_file(file);
    }
    stale.len()
}

pub fn ended_status(mut s: Status, updated: u64) -> Status {
    s.state = State::Stopped;
    s.error = None;
    s.updated = updated;
    s
}

pub fn drain_inbox(paths: &Paths, name: &str) -> Vec<Msg> {
    let dir = paths.inbox(name);
    let files = message_files(&dir);
    if files.is_empty() {
        return Vec::new();
    }
    let picked_dir = paths.picked(name);
    let _ = fs::create_dir_all(&picked_dir);
    let mut out = Vec::new();
    for f in files {
        let file = dir.join(&f);
        let Some(msg) = read_json::<Msg>(&file).filter(|m| !m.id.is_empty()) else {
            let _ = fs::remove_file(&file);
            continue;
        };
        if fs::rename(&file, picked_dir.join(format!("{}.json", msg.id))).is_err() {
            continue;
        }
        let mut val = serde_json::to_value(&msg).expect("a Msg serializes");
        val["state"] = "picked".into();
        val["at"] = now_ms().into();
        let _ = append_jsonl(&paths.inbox_log(name), &val);
        out.push(msg);
    }
    out
}

pub fn read_picked(paths: &Paths, name: &str) -> Vec<Picked> {
    let dir = paths.picked(name);
    let mut out: Vec<Picked> = message_files(&dir)
        .into_iter()
        .filter_map(|f| read_json::<Picked>(&dir.join(f)))
        .filter(|m| !m.msg.id.is_empty())
        .collect();
    out.sort_by_key(|m| m.msg.ts);
    out
}

pub fn hold_picked(paths: &Paths, name: &str, m: &Picked) -> io::Result<()> {
    write_json(&paths.picked(name).join(format!("{}.json", m.msg.id)), m)
}

pub fn write_receipt(paths: &Paths, name: &str, id: &str, state: &str, why: Option<String>) {
    let r = Receipt { id: id.to_string(), state: state.to_string(), at: now_ms(), why };
    let _ = append_jsonl(&paths.inbox_log(name), &r);
}

pub fn clear_picked(
    paths: &Paths,
    name: &str,
    id: &str,
    receipt_state: Option<(&str, Option<String>)>,
) {
    let _ = fs::remove_file(paths.picked(name).join(format!("{id}.json")));
    if let Some((st, why)) = receipt_state {
        write_receipt(paths, name, id, st, why);
    }
}

pub fn mailbox(paths: &Paths, name: &str) -> Vec<Mail> {
    let mail = |m: Msg, state: &str, since: Option<u64>| Mail {
        since: since.unwrap_or(m.ts),
        id: m.id,
        from: m.from,
        kind: m.kind,
        text: m.text,
        ts: m.ts,
        state: state.to_string(),
    };
    let inbox_dir = paths.inbox(name);
    let mut out: Vec<Mail> = message_files(&inbox_dir)
        .into_iter()
        .filter_map(|f| read_json::<Msg>(&inbox_dir.join(f)))
        .filter(|m| !m.id.is_empty())
        .map(|m| mail(m, "queued", None))
        .collect();
    for m in read_picked(paths, name) {
        let state = if m.held.is_some() { "held" } else { "picked" };
        out.push(mail(m.msg, state, m.held.or(m.picked_at)));
    }
    out.retain(|m| !matches!(m.kind, MsgKind::Stop | MsgKind::End | MsgKind::Settings));
    out.sort_by_key(|m| m.ts);
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentMail {
    pub id: String,
    pub from: String,
    pub kind: String,
    pub text: String,
    pub ts: u64,
    pub picked: Option<u64>,
    pub landed: Option<u64>,
    pub dropped: Option<String>,
}

pub fn recent_mail(paths: &Paths, name: &str, limit: usize) -> Vec<RecentMail> {
    let mut all: Vec<RecentMail> = Vec::new();
    for l in read_jsonl::<serde_json::Value>(&paths.inbox_log(name), Some(400)) {
        let text = |k| l.get(k).and_then(|v| v.as_str());
        let Some(id) = text("id") else {
            continue;
        };
        let seen = all.iter_mut().find(|m| m.id == id);
        match (text("kind"), seen) {
            (Some(kind), None) => all.push(RecentMail {
                id: id.to_string(),
                from: text("from").unwrap_or("").to_string(),
                kind: kind.to_string(),
                text: text("text").unwrap_or("").to_string(),
                ts: l.get("ts").and_then(|v| v.as_u64()).unwrap_or(0),
                picked: l.get("at").and_then(|v| v.as_u64()),
                landed: None,
                dropped: None,
            }),
            (None, Some(m)) => match text("state") {
                Some("landed") => m.landed = l.get("at").and_then(|v| v.as_u64()),
                Some("dropped") => m.dropped = Some(text("why").unwrap_or("dropped").to_string()),
                _ => {}
            },
            _ => {}
        }
    }
    let filtered: Vec<RecentMail> = all
        .into_iter()
        .filter(|m| !matches!(m.kind.as_str(), "stop" | "end" | "settings"))
        .collect();
    filtered[filtered.len().saturating_sub(limit)..].to_vec()
}

pub fn agent_node(paths: &Paths, name: &str) -> Option<String> {
    read_json::<AgentNodeRef>(&paths.agent_node(name)).map(|r| r.node)
}

pub fn node_live(paths: &Paths, node: &str) -> Option<NodeLive> {
    read_json::<NodeLive>(&paths.node_live(node))
}

pub fn list_agents(paths: &Paths) -> Vec<String> {
    dir_names(&paths.agents(), |n| is_valid_name(n) && paths.status(n).exists())
}

pub fn read_status(paths: &Paths, name: &str) -> Option<Status> {
    read_json::<Status>(&paths.status(name))
}

pub fn live_status(paths: &Paths, name: &str) -> Option<Status> {
    let mut s = read_status(paths, name)?;
    let Some(node) = agent_node(paths, name) else {
        if !matches!(s.state, State::Stopped | State::Dead) && !is_running(s.pid, s.started) {
            s.state = State::Dead;
        }
        return Some(s);
    };
    s.node = Some(node.clone());
    s.tmux = s.tmux.map(|t| format!("{node}:{t}"));
    s.session_file = s.session_file.and_then(|sf| {
        Path::new(&sf)
            .file_name()
            .map(|b| paths.session_dir(name).join(b).to_string_lossy().into_owned())
    });
    if s.state == State::Dead {
        let ends = pending_ends(&[paths.inbox(name)]);
        let intent = crate::dead::end_intent(paths, &s);
        if ends.is_empty() && intent.is_none() {
            return Some(s);
        }
        let latest = ends.iter().map(|(_, m)| m.ts).chain(intent).fold(s.updated, u64::max);
        return Some(ended_status(s, latest));
    }
    if s.state == State::Stopped {
        return Some(s);
    }
    let live = node_live(paths, &node);
    let now = now_ms();
    let offline_reason = match &live {
        None => Some(format!("{node} not seen yet")),
        Some(l) if l.state != NodeState::On => Some(format!("{node} {}", l.state.as_str())),
        Some(l) if now.saturating_sub(l.at) > 30_000 => Some(format!("{node} not heard from")),
        _ => None,
    };
    if let Some(reason) = offline_reason {
        s.state = State::Offline;
        s.offline = Some(reason);
        return Some(s);
    }
    if live.and_then(|l| l.agents?.get(name).map(|a| !a.running)) == Some(true) {
        s.state = State::Dead;
    }
    Some(s)
}

pub fn archive_after_ms() -> u64 {
    let hours = std::env::var("PERCH_ARCHIVE_HOURS").ok().and_then(|v| v.parse::<f64>().ok());
    (hours.unwrap_or(24.0) * 3_600_000.0).max(0.0) as u64
}

/// The boss's own list (its prompt table, `workers`, its widget) archives ended workers sooner than
/// the dashboard: `PERCH_BOSS_ARCHIVE_HOURS`, default 1. Each listed row is prompt text on every change.
pub fn boss_archive_after_ms() -> u64 {
    let hours = std::env::var("PERCH_BOSS_ARCHIVE_HOURS").ok().and_then(|v| v.parse::<f64>().ok());
    (hours.unwrap_or(1.0) * 3_600_000.0).max(0.0) as u64
}

pub fn is_archived(s: &Status, questions: &[Question], now: u64) -> bool {
    is_archived_after(s, questions, now, archive_after_ms())
}

pub fn is_archived_after(s: &Status, questions: &[Question], now: u64, after_ms: u64) -> bool {
    s.role != Role::Boss
        && s.state == State::Stopped
        && (s.routine == Some(true) || now.saturating_sub(s.updated) > after_ms)
        && !questions.iter().any(|q| q.worker.as_deref() == Some(s.name.as_str()))
}

pub fn presences(paths: &Paths) -> Vec<Presence> {
    let dir = paths.present();
    message_files(&dir)
        .into_iter()
        .filter_map(|f| read_json::<Presence>(&dir.join(f)))
        .filter(|x| is_running(x.pid, x.started))
        .collect()
}

pub fn open_questions(paths: &Paths) -> Vec<Question> {
    let dir = paths.questions();
    let mut out: Vec<Question> = message_files(&dir)
        .into_iter()
        .filter_map(|f| read_json::<Question>(&dir.join(f)))
        .filter(|q| q.answered.is_none())
        .collect();
    out.sort_by_key(|q| q.ts);
    out
}

pub fn append_chat(paths: &Paths, mut line: ChatLine) -> io::Result<()> {
    if line.ts == 0 {
        line.ts = now_ms();
    }
    append_jsonl(&paths.chat(), &line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn safe_name_and_human_size_match_reference() {
        assert_eq!(safe_name("../../settings.json"), "settings.json");
        assert_eq!(safe_name(".bashrc"), "bashrc");
        assert_eq!(safe_name("Notes für Alice.md"), "Notes_für_Alice.md");
        assert_eq!(safe_name("a\\b\\c d$e.txt"), "c_d_e.txt");
        assert_eq!(safe_name("..."), "file");
        assert!(safe_name(&format!("{}.txt", "a".repeat(200))).len() <= 120);
        assert_eq!(human_size(500), "500 B");
        assert_eq!(human_size(1500), "1.5 kB");
        assert_eq!(human_size(12_000), "12 kB");
    }

    #[test]
    fn inbox_drain_hold_and_receipt_roundtrip() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let msg = Msg {
            from: "boss".into(),
            kind: MsgKind::Message,
            text: "hello worker".into(),
            ..Default::default()
        };
        let sent = send_msg(&paths, "w1", msg).unwrap();
        assert_eq!(mailbox(&paths, "w1").len(), 1);
        assert_eq!(mailbox(&paths, "w1")[0].state, "queued");

        let drained = drain_inbox(&paths, "w1");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].id, sent.id);
        assert_eq!(mailbox(&paths, "w1")[0].state, "picked");

        clear_picked(&paths, "w1", &sent.id, Some(("landed", None)));
        assert!(mailbox(&paths, "w1").is_empty());
        let recent = recent_mail(&paths, "w1", 5);
        assert_eq!(recent.len(), 1);
        assert!(recent[0].landed.is_some());
    }

    #[test]
    fn worker_choice_precedence_and_downgrade() {
        let mut s = default_settings();
        s.worker = ModelChoice {
            model: "p/default".into(),
            thinking: "high".into(),
        };
        s.worker_models = vec![WorkerModel {
            model: "p/fast".into(),
            thinking: "low".into(),
            note: Some("quick tasks".into()),
        }];
        let avail = vec![
            AvailableModel {
                id: "p/default".into(),
                provider: "p".into(),
                name: "default".into(),
                reasoning: true,
                thinking: vec!["off".into(), "low".into(), "medium".into()],
                context_window: None,
            },
            AvailableModel {
                id: "p/fast".into(),
                provider: "p".into(),
                name: "fast".into(),
                reasoning: true,
                thinking: vec!["off".into(), "low".into(), "high".into()],
                context_window: None,
            },
        ];
        // Downgrade default thinking high -> medium when model lacks high
        let c = worker_choice(&s, None, None, Some(&avail)).unwrap();
        assert_eq!(c.model, "p/default");
        assert_eq!(c.thinking, "medium");
        assert!(c.note.unwrap().contains("using medium"));

        // Explicit level beats catalogue
        let c2 = worker_choice(&s, Some("p/fast"), Some("high"), Some(&avail)).unwrap();
        assert_eq!(c2.thinking, "high");

        // Unknown model rejected with catalogue in message
        let err = worker_choice(&s, Some("p/nope"), None, Some(&avail)).unwrap_err();
        assert!(err.contains("p/fast") && err.contains("quick tasks"));
    }
}
