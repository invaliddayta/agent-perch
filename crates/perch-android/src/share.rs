//! What another app shares with perch through Android's share sheet. The shim copies each stream
//! into `cache/share/…` while the sender's read grant holds and hands the batch over (`share`).
//! The page takes it once (`perchApp.shared()` → `shareTake`), puts the text in the boss chat's
//! composer and fetches every file from an address only this WebView answers (`shareFile`), so
//! they become attachments like picked ones.

use crate::engine::{Engine, lock};
use crate::util::{hex, random_bytes, take_chars, uri_parts};
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};

/// The page fetches `<server>/app-share/<token>`; the request never leaves the phone.
const PREFIX: &str = "/app-share/";
/// A taken file stays this long for the page to fetch it, then the next share clears it.
const KEEP_MS: i64 = 10 * 60_000;
const MAX_TEXT: usize = 20_000;
const MAX_FILES: usize = 18;

struct File {
    token: String,
    path: PathBuf,
    name: String,
    mime: String,
    taken: Option<i64>,
}

#[derive(Default)]
pub(crate) struct Share {
    /// Shared text the page has not taken yet.
    text: String,
    files: Vec<File>,
}

/// The file name of a shared stream: no path, no control characters; "" if nothing is left.
fn clean_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let base: String = base.chars().filter(|c| !c.is_control()).collect();
    match base.trim() {
        "." | ".." => String::new(),
        b => take_chars(b, 120),
    }
}

/// A shared link comes as its address with the page title as subject: both go in the message.
fn shared_text(subject: &str, text: &str, files: bool) -> String {
    let (s, t) = (subject.trim(), text.trim());
    let out = if t.is_empty() {
        // With files the subject is only their title.
        if files { String::new() } else { s.to_string() }
    } else if s.is_empty() || t.contains(s) {
        t.to_string()
    } else {
        format!("{s}\n{t}")
    };
    take_chars(&out, MAX_TEXT)
}

impl Engine {
    fn share_dir(&self) -> PathBuf {
        self.cfg.cache_dir.join("share")
    }

    /// A new process has nothing to hand over: what the last one left is removed.
    pub(crate) fn share_reset(&self) {
        let _ = std::fs::remove_dir_all(self.share_dir());
    }

    /// A share from another app: `{subject, text, files: [{path, name, mime}]}` with the copies
    /// the shim made. Returns the JS that makes a loaded page take it, or what to tell the user.
    pub fn share_add(&self, a: &Value) -> Value {
        let now = self.now();
        let dir = self.share_dir();
        let mut sh = lock(&self.share);
        sh.files.retain(|f| {
            let old = f.taken.is_some_and(|t| now - t > KEEP_MS);
            if old {
                let _ = std::fs::remove_file(&f.path);
            }
            !old
        });
        let str_of = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        let offered = a.get("files").and_then(Value::as_array).map_or(0, Vec::len);
        let mut added = 0;
        for f in a.get("files").and_then(Value::as_array).into_iter().flatten().take(MAX_FILES) {
            let path = PathBuf::from(str_of(f, "path"));
            // Only the shim's own copies: never a path another app could name.
            let inside = path.starts_with(&dir) && path.components().all(|c| matches!(c, Component::Normal(_) | Component::RootDir));
            if !inside || !is_file(&path) {
                continue;
            }
            let mime = str_of(f, "mime");
            sh.files.push(File {
                token: hex(&random_bytes::<16>()),
                path,
                name: clean_name(&str_of(f, "name")),
                mime: if mime.is_empty() { "application/octet-stream".into() } else { mime },
                taken: None,
            });
            added += 1;
        }
        let text = shared_text(&str_of(a, "subject"), &str_of(a, "text"), added > 0);
        if !text.is_empty() {
            if !sh.text.is_empty() {
                sh.text.push('\n');
            }
            sh.text.push_str(&text);
        }
        if added == 0 && text.is_empty() {
            return json!({"say": if offered > 0 { "perch could not read what was shared" } else { "Nothing to share with perch" }});
        }
        let mut r = json!({"js": "window.perchShared&&perchShared()"});
        if added < offered {
            r["say"] = json!(format!("perch could read only {added} of {offered} shared files"));
        }
        r
    }

    /// What the page has not taken yet, once: `{text, files: [{url, name, type}]}` as JSON text.
    pub fn share_take(&self) -> String {
        let now = self.now();
        let mut sh = lock(&self.share);
        let text = std::mem::take(&mut sh.text);
        let files: Vec<Value> = sh
            .files
            .iter_mut()
            .filter(|f| f.taken.is_none())
            .map(|f| {
                f.taken = Some(now);
                json!({"url": format!("{PREFIX}{}", f.token), "name": f.name, "type": f.mime})
            })
            .collect();
        json!({"text": text, "files": files}).to_string()
    }

    /// The copy behind a share address the page requests: `{path, mime}`, or `{}` for any other
    /// request (also another site's, or an address of an earlier share).
    pub fn share_file(&self, url: &str) -> Value {
        if !self.same_server(url) {
            return json!({});
        }
        let (scheme, _, _) = uri_parts(url);
        let rest = &url[scheme.len() + 3..];
        let path = rest.find('/').map_or("", |i| &rest[i..]);
        let path = path.split(['?', '#']).next().unwrap_or_default();
        let Some(token) = path.strip_prefix(PREFIX).filter(|t| !t.is_empty()) else {
            return json!({});
        };
        match lock(&self.share).files.iter().find(|f| f.token == token) {
            Some(f) => json!({"path": f.path, "mime": f.mime}),
            None => json!({}),
        }
    }
}

fn is_file(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_text() {
        assert_eq!(clean_name("Screenshot_1.png"), "Screenshot_1.png");
        assert_eq!(clean_name("../../files/perch-prefs.json"), "perch-prefs.json");
        assert_eq!(clean_name("a\\b\u{0}.pdf"), "b.pdf");
        assert_eq!(clean_name(".."), "");
        assert_eq!(clean_name(""), "");
        assert_eq!(shared_text("A title", "https://example.org/x", false), "A title\nhttps://example.org/x");
        assert_eq!(shared_text("", " https://example.org/x ", false), "https://example.org/x");
        assert_eq!(shared_text("x", "see x here", false), "see x here");
        assert_eq!(shared_text("IMG_1.jpg", "", true), "", "a file's title is not a message");
        assert_eq!(shared_text("only a subject", "", false), "only a subject");
        assert_eq!(shared_text("", &"a".repeat(30_000), false).len(), MAX_TEXT);
    }
}
