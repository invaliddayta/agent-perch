//! The prebuilt UI bundle (`opts.dist`, read-only: never built or wiped here),
//! `/media/*` images, and the file helpers shared by every file route: `O_NOFOLLOW` opens,
//! containment under a root, streamed bodies.

use crate::http::{self, Resp};
use axum::body::{Body, Bytes};
use axum::http::{header, Response};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

/// `TYPES` of server.ts (+ `.wasm`, `.jpeg`, `.ico`).
pub fn mime(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "wasm" => "application/wasm",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Open a regular file without following a symlink in its last component.
pub fn open_regular(path: &Path) -> io::Result<File> {
    let f = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC).open(path)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(f)
}

/// A file under `root` named by the URL-encoded `rel`, or why not: `Err(400)` for a malformed
/// escape (TS: uncaught URIError), `Err(404)` for anything outside root, missing, a symlink
/// (anywhere below root) or not a regular file.
pub fn resolve(root: &Path, rel: &str) -> Result<(PathBuf, File), u16> {
    let decoded = http::decode_uri_component(rel).map_err(|_| 400u16)?;
    if decoded.is_empty() || decoded.contains('\0') {
        return Err(404);
    }
    let rel = Path::new(&decoded);
    let mut path = root.to_path_buf();
    for c in rel.components() {
        match c {
            Component::Normal(s) => {
                path.push(s);
                // No symlinks anywhere under the root (the TS server followed them).
                if std::fs::symlink_metadata(&path).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                    return Err(404);
                }
            }
            Component::CurDir => {}
            _ => return Err(404),
        }
    }
    if !path.starts_with(root) || path == root {
        return Err(404);
    }
    let f = open_regular(&path).map_err(|_| 404u16)?;
    Ok((path, f))
}

/// Stream `len` bytes of `file` from `start` in 64 KiB chunks.
pub fn file_body(file: File, start: u64, len: u64) -> Body {
    let state = (Some(file), start, len, false);
    let s = futures_util::stream::unfold(state, |(file, pos, left, sought)| async move {
        let mut file = file?;
        if left == 0 {
            return None;
        }
        let res = tokio::task::spawn_blocking(move || {
            if !sought && pos > 0 {
                file.seek(SeekFrom::Start(pos))?;
            }
            let mut buf = vec![0u8; left.min(64 * 1024) as usize];
            let n = file.read(&mut buf)?;
            buf.truncate(n);
            Ok::<_, io::Error>((file, buf))
        })
        .await;
        match res {
            Ok(Ok((_, buf))) if buf.is_empty() => None,
            Ok(Ok((file, buf))) => {
                let n = buf.len() as u64;
                Some((Ok::<Bytes, io::Error>(Bytes::from(buf)), (Some(file), pos + n, left - n, true)))
            }
            Ok(Err(e)) => Some((Err(e), (None, pos, 0, true))),
            Err(e) => Some((Err(io::Error::other(e)), (None, pos, 0, true))),
        }
    });
    Body::from_stream(s)
}

/// Whether the client takes `gzip` (`Accept-Encoding`, q=0 refused).
pub fn accepts_gzip(accept: Option<&str>) -> bool {
    accept.is_some_and(|a| {
        a.split(',').any(|t| {
            let mut it = t.split(';').map(str::trim);
            let name = it.next().unwrap_or("");
            (name.eq_ignore_ascii_case("gzip") || name == "*")
                && !it.any(|p| p.strip_prefix("q=").is_some_and(|q| q.parse::<f32>().is_ok_and(|q| q == 0.0)))
        })
    })
}

/// A UI bundle file: its precompressed `<name>.gz` sibling (written by `scripts/build-web.sh`)
/// when the client takes gzip, else the file itself. Rust-rewrite addition: the TS server sent
/// its 480 KB bundle uncompressed; this makes the measured gz first-visit size the wire size.
pub fn serve_dist(root: &Path, rel: &str, cache: &str, gzip: bool) -> Resp {
    if gzip
        && let Ok((_, gz)) = resolve(root, &format!("{rel}.gz"))
        && let Ok((orig, _)) = resolve(root, rel)
    {
        let len = gz.metadata().map(|m| m.len()).unwrap_or(0);
        return Response::builder()
            .header(header::CONTENT_TYPE, mime(&orig))
            .header(header::CONTENT_ENCODING, "gzip")
            .header(header::VARY, "Accept-Encoding")
            .header(header::CONTENT_LENGTH, len.to_string())
            .header(header::CACHE_CONTROL, cache)
            .body(file_body(gz, 0, len))
            .unwrap();
    }
    let mut r = serve_file(root, rel, cache);
    if r.status().is_success() {
        r.headers_mut().insert(header::VARY, header::HeaderValue::from_static("Accept-Encoding"));
    }
    r
}

pub fn serve_file(root: &Path, rel: &str, cache: &str) -> Resp {
    match resolve(root, rel) {
        Ok((path, file)) => {
            let len = file.metadata().map(|m| m.len()).unwrap_or(0);
            Response::builder()
                .header(header::CONTENT_TYPE, mime(&path))
                .header(header::CONTENT_LENGTH, len.to_string())
                .header(header::CACHE_CONTROL, cache)
                .body(file_body(file, 0, len))
                .unwrap()
        }
        Err(400) => http::text(400, "bad path"),
        Err(_) => http::not_found(),
    }
}

/// Content-hashed asset names (`main-1a2b3c4d.js`, `perch_ui_bg.0123abcd.wasm`) never change:
/// cache them for a year. Others keep the TS server's 5 minutes.
pub fn asset_cache(rel: &str) -> &'static str {
    let name = rel.rsplit('/').next().unwrap_or("");
    let stem = name.split('.').next().unwrap_or("");
    let parts = name.split('.').skip(1).collect::<Vec<_>>();
    let hexy = |s: &str| s.len() >= 8 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let hashed = stem.rsplit(['-', '_']).next().is_some_and(|s| s != stem && hexy(s))
        || parts.iter().rev().skip(1).any(|p| hexy(p));
    if hashed { "public, max-age=31536000, immutable" } else { "public, max-age=300" }
}

/// Startup preflight: the bundle must be there (fail at once with one clear line, not later).
pub fn preflight(dist: &Path) -> Result<(), String> {
    if !dist.join("index.html").is_file() {
        return Err(format!(
            "perch web: no UI bundle at {} (index.html missing); build it once with scripts/build-web.sh and point PERCH_WEB_DIST at it",
            dist.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashed_assets_are_immutable() {
        assert_eq!(asset_cache("main-1a2b3c4d.js"), "public, max-age=31536000, immutable");
        assert_eq!(asset_cache("perch_ui_bg.0123abcd.wasm"), "public, max-age=31536000, immutable");
        assert_eq!(asset_cache("main.js"), "public, max-age=300");
        assert_eq!(asset_cache("perch_ui_bg.wasm"), "public, max-age=300");
        assert_eq!(asset_cache("chunk-abc.js"), "public, max-age=300");
    }

    #[test]
    fn resolve_refuses_tricks() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("dist");
        std::fs::create_dir_all(root.join("assets")).unwrap();
        std::fs::write(root.join("assets/a.js"), "x").unwrap();
        std::fs::write(t.path().join("secret"), "TOPSECRET").unwrap();
        std::os::unix::fs::symlink(t.path().join("secret"), root.join("assets/link.js")).unwrap();
        let a = root.join("assets");
        assert!(resolve(&a, "a.js").is_ok());
        assert_eq!(resolve(&a, "..%2Fsecret").err(), Some(404));
        assert_eq!(resolve(&a, "%2e%2e/%2e%2e/secret").err(), Some(404));
        assert_eq!(resolve(&a, "link.js").err(), Some(404));
        assert_eq!(resolve(&a, "%E0%A4%A").err(), Some(400));
        assert_eq!(resolve(&a, "/etc/passwd").err(), Some(404));
        assert_eq!(resolve(&a, "%2Fetc%2Fpasswd").err(), Some(404));
        assert_eq!(resolve(&a, "nope.js").err(), Some(404));
        assert_eq!(resolve(&a, "").err(), Some(404));
    }
}
