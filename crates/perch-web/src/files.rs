//! Files of any type in the chat (`web/files.ts`): upload (streamed to `files/`, 0600, dir 0700),
//! download (always an attachment, sandboxed), and the check of a message's file list.

use crate::http::{self, Resp};
use axum::body::Body;
use axum::http::{header, HeaderMap, Response};
use futures_util::StreamExt;
use perch_core::paths::Paths;
use perch_core::store::{human_size, is_valid_file_name, new_file_path, original_name};
use perch_types::ChatFile;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

/// `GET /files/<name>`: a stored file as a download, never rendered; nothing outside files/.
pub fn download(paths: &Paths, raw: &str) -> Resp {
    let name = http::decode_uri_component(raw).unwrap_or_default();
    if !is_valid_file_name(&name) {
        return http::not_found();
    }
    let path = paths.files_dir().join(&name);
    if !path.exists() {
        let _ = perch_core::uploads::restore(paths, &format!("files/{name}"));
    }
    let Ok(file) = crate::statics::open_regular(&path) else { return http::not_found() };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let orig = original_name(&name);
    let ascii: String = orig.chars().map(|c| if (' '..='~').contains(&c) && c != '"' && c != '\\' { c } else { '_' }).collect();
    // JS replaces per UTF-16 unit: a non-BMP character becomes two underscores.
    let ascii: String = orig
        .chars()
        .zip(ascii.chars())
        .flat_map(|(o, a)| std::iter::repeat_n(a, if a == '_' && (o as u32) > 0xFFFF { 2 } else { 1 }))
        .collect();
    Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, len.to_string())
        .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{}", http::encode_uri_component(orig)))
        .header(header::CONTENT_SECURITY_POLICY, "default-src 'none'; sandbox")
        .header(header::CACHE_CONTROL, "private, max-age=31536000, immutable")
        .body(crate::statics::file_body(file, 0, len))
        .unwrap()
}

/// `POST /api/upload?name=<original name>`, the raw file as the body: streamed to files/, 0600.
pub async fn upload(paths: &Paths, max: u64, name: Option<&str>, headers: &HeaderMap, body: Body) -> Resp {
    let orig = name.unwrap_or("");
    if orig.trim().is_empty() || orig.encode_utf16().count() > 400 {
        return http::bad("name: the file's name");
    }
    let over = || http::err(format!("files must be under {}", human_size(max)), 413);
    let declared: f64 = http::header_str(headers, "content-length").and_then(|v| v.trim().parse().ok()).unwrap_or(0.0);
    if declared > max as f64 {
        return over();
    }
    let path = match new_file_path(paths, orig) {
        Ok(p) => p,
        Err(e) => return http::bad(format!("upload broke off: {e}")),
    };
    let mut file = match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(&path) {
        Ok(f) => f,
        Err(e) => return http::bad(format!("upload broke off: {e}")),
    };
    let mut size: u64 = 0;
    let mut err: Option<Resp> = None;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(c) => {
                size += c.len() as u64;
                if size > max {
                    err = Some(over());
                    break;
                }
                if let Err(e) = file.write_all(&c) {
                    err = Some(http::bad(format!("upload broke off: {e}")));
                    break;
                }
            }
            Err(e) => {
                err = Some(http::bad(format!("upload broke off: {e}")));
                break;
            }
        }
    }
    drop(file);
    if err.is_none() && size == 0 {
        err = Some(http::bad("empty file"));
    }
    if let Some(e) = err {
        let _ = std::fs::remove_file(&path);
        return e;
    }
    let name = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    http::ok(&serde_json::json!({ "ok": true, "name": name, "size": size }))
}

/// A message's `files` (names from /api/upload): their chat entries and paths, or an error.
pub fn chat_files(paths: &Paths, files: Option<&serde_json::Value>) -> Result<(Vec<ChatFile>, Vec<String>), String> {
    let list = files.and_then(|f| f.as_array()).cloned().unwrap_or_default();
    if list.len() > 10 {
        return Err("at most 10 files per message".into());
    }
    let mut out = Vec::new();
    for f in &list {
        let Some(name) = f.as_str().filter(|n| is_valid_file_name(n)) else {
            return Err("unknown file: upload it first".into());
        };
        match std::fs::metadata(paths.file(name)) {
            Ok(m) if m.is_file() => out.push(ChatFile { name: name.to_string(), size: m.len() }),
            _ => return Err("unknown file: upload it first".into()),
        }
    }
    let paths_out = out.iter().map(|f| paths.file(&f.name).to_string_lossy().into_owned()).collect();
    Ok((out, paths_out))
}
