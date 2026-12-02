//! Port of TS `test/files.ts`: files in the chat, no agents. Upload (streamed, 0600 in a 0700
//! dir, limit, cross-origin refused, names sanitised), a chat message with files (chat line, the
//! boss's inbox message and its "[file attached: ...]" lines), download (attachment,
//! octet-stream, no path tricks), and keep_file, which the boss's tell/answer use to pass files on.
//! One test: it sets PERCH_UPLOAD_MAX for keep_file (process-wide).

mod common;
use common::*;
use perch_core::store::{file_note, is_valid_file_name, keep_file, safe_name};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;

fn mode(p: &std::path::Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

fn count(d: &std::path::Path) -> usize {
    std::fs::read_dir(d).map(|r| r.count()).unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_upload_chat_download_keep() {
    isolate();
    // SAFETY: the only test of this binary; set before any other thread reads it.
    unsafe { std::env::set_var("PERCH_UPLOAD_MAX", "64K") };
    let s = serve_with(|_, cfg, _| cfg.upload_max = perch_core::store::upload_max()).await;
    let home = s.home.clone();
    let paths = perch_core::Paths::new(&home);
    let origin = s.url("");
    let c = client();
    let up = |name: &str, body: Vec<u8>, origin: &str| {
        let req = c
            .post(s.url(&format!("/api/upload?name={}", urlenc(name))))
            .header("origin", origin.to_string())
            .body(body);
        async move { req.send().await.unwrap() }
    };
    let chat_post = |data: Value| {
        let req = c.post(s.url("/api/chat")).header("origin", origin.clone()).json(&data);
        async move { req.send().await.unwrap() }
    };
    let st: Value = c.get(s.url("/api/state")).send().await.unwrap().json().await.unwrap();
    assert_eq!(st["uploadMax"], 64 << 10, "state carries the upload limit (PERCH_UPLOAD_MAX)");

    // ------------------------------------------------ upload
    let md = "# Notes\n\nsome text\n";
    let mut pdf = b"%PDF-1.4\n".to_vec();
    pdf.extend(vec![7u8; 3000]);
    pdf.extend(b"\n%%EOF\n");
    let r1: Value = up("Notes für Alice.md", md.into(), &origin).await.json().await.unwrap();
    let r2: Value = up("report.pdf", pdf.clone(), &origin).await.json().await.unwrap();
    let n1 = r1["name"].as_str().unwrap().to_string();
    let n2 = r2["name"].as_str().unwrap().to_string();
    assert!(is_valid_file_name(&n1) && n1.ends_with("-Notes_für_Alice.md") && r1["size"] == md.len(), "upload: unique prefix + sanitised name ({n1})");
    assert_eq!(std::fs::read(paths.file(&n2)).unwrap(), pdf, "upload: bytes kept");
    assert!(mode(&paths.file(&n1)) == 0o600 && mode(&paths.files_dir()) == 0o700, "upload: file 0600, dir 0700");
    let trav: Value = up("../../settings.json", b"x".to_vec(), &origin).await.json().await.unwrap();
    let tn = trav["name"].as_str().unwrap_or("");
    assert!(tn.ends_with("-settings.json") && paths.file(tn).is_file(), "upload: a path in the name stays a name ({tn})");
    let hidden: Value = up(".bashrc", b"x".to_vec(), &origin).await.json().await.unwrap();
    assert!(hidden["name"].as_str().unwrap_or("").ends_with("-bashrc"), "upload: no hidden names");
    let before = count(&paths.files_dir());
    let big = up("big.bin", vec![0u8; (64 << 10) + 1], &origin).await;
    assert!(big.status() == 413 && count(&paths.files_dir()) == before, "upload over the limit refused, nothing left ({})", big.status());
    // Without content-length (a stream): the limit still holds.
    let mut req = format!("POST /api/upload?name=big2.bin HTTP/1.1\r\nHost: {}\r\nOrigin: {origin}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n", s.addr);
    for _ in 0..20 {
        req.push_str(&format!("{:x}\r\n{}\r\n", 8 << 10, "\0".repeat(8 << 10)));
    }
    req.push_str("0\r\n\r\n");
    let big2 = raw(s.addr, &req);
    assert!(big2.starts_with("HTTP/1.1 413") && count(&paths.files_dir()) == before, "streamed upload over the limit refused ({})", big2.lines().next().unwrap_or(""));
    assert_eq!(up("empty.txt", vec![], &origin).await.status(), 400, "empty upload refused");
    assert_eq!(up("", b"x".to_vec(), &origin).await.status(), 400, "upload without a name refused");
    let evil = up("x.txt", b"x".to_vec(), "https://evil.example").await;
    assert!(evil.status() == 403 && count(&paths.files_dir()) == before, "cross-origin upload refused");

    // ------------------------------------------------ chat with files
    assert!(chat_post(json!({ "text": "read these", "files": [n1, n2] })).await.status().is_success(), "chat message with two files");
    let chat = std::fs::read_to_string(paths.chat()).unwrap();
    let line: Value = serde_json::from_str(chat.lines().last().unwrap()).unwrap();
    assert!(
        line["files"].as_array().map(Vec::len) == Some(2) && line["files"][0]["name"] == n1.as_str() && line["files"][1]["size"] == pdf.len(),
        "chat line lists the files with sizes: {line}"
    );
    let inbox: Vec<Value> = std::fs::read_dir(paths.inbox("boss"))
        .unwrap()
        .flatten()
        .filter_map(|e| serde_json::from_str(&std::fs::read_to_string(e.path()).ok()?).ok())
        .collect();
    let msg = inbox.iter().find(|m| m["text"].as_str().unwrap_or("").starts_with("read these")).expect("boss message");
    let (p1, p2) = (paths.file(&n1).to_string_lossy().into_owned(), paths.file(&n2).to_string_lossy().into_owned());
    assert!(msg["files"][0] == p1.as_str() && msg["files"][1] == p2.as_str(), "the boss's message carries the paths");
    let text = msg["text"].as_str().unwrap();
    assert!(
        text.contains(&format!("\n[file attached: {p1} (text/markdown, {} B)]", md.len())) && text.contains(&format!("\n[file attached: {p2} (application/pdf, 3.0 kB)]")),
        "one [file attached: <path> (<type>, <size>)] line per file: {text}"
    );
    chat_post(json!({ "files": [n1] })).await;
    assert_eq!(std::fs::read_to_string(paths.chat()).unwrap().lines().count(), 2, "files alone are a message");
    let eleven: Vec<String> = vec![n1.clone(); 11];
    for bad in [json!(["../settings.json"]), json!(["fabcdefgh12-nothere.md"]), json!([format!("{n1}/..")]), json!([1]), json!(eleven)] {
        let r = chat_post(json!({ "text": "x", "files": bad })).await;
        let code = r.status();
        let e: Value = r.json().await.unwrap();
        assert_eq!(code, 400, "chat refuses files {bad}: {e}");
    }

    // ------------------------------------------------ download
    let d = c.get(s.url(&format!("/files/{}", urlenc(&n1)))).send().await.unwrap();
    let h = d.headers().clone();
    assert!(d.status().is_success() && d.text().await.unwrap() == md, "download: the bytes");
    assert!(h["content-type"] == "application/octet-stream" && h["x-content-type-options"] == "nosniff", "download: octet-stream, nosniff");
    let cd = h["content-disposition"].to_str().unwrap();
    assert!(
        cd.starts_with("attachment;") && cd.contains(&format!("filename*=UTF-8''{}", urlenc("Notes_für_Alice.md"))) && cd.contains("filename=\"Notes_f_r_Alice.md\""),
        "download: attachment with the original name ({cd})"
    );
    std::fs::write(home.join("secret.txt"), "TOPSECRET").unwrap();
    for path in [
        "/files/..%2Fsecret.txt".to_string(),
        "/files/%2e%2e%2fsecret.txt".into(),
        "/files/../secret.txt".into(),
        "/files/fabcdefgh12-nothere.md".into(),
        "/files/%E0%A4%A".into(),
        format!("/files/{}%2F..%2F..%2Fsecret.txt", urlenc(&n1)),
        "/files/".into(),
    ] {
        let out = raw(s.addr, &format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"));
        assert!(out.starts_with("HTTP/1.1 404") && !out.contains("TOPSECRET"), "no download outside files/: {path}: {out}");
    }

    // ------------------------------------------------ upload archive: never deleted, back on first use
    for f in std::fs::read_dir(paths.inbox("boss")).into_iter().flatten().flatten() {
        std::fs::remove_file(f.path()).unwrap(); // the boss took the messages: nothing pending
    }
    let later = perch_core::fs_util::now_ms() + 62 * 86_400_000;
    let (done, errs) = perch_core::uploads::archive_uploads(&paths, later, 30, &[]);
    assert!(errs.is_empty() && done.iter().any(|a| a.name == format!("files/{n2}")), "archived: {done:?} {errs:?}");
    assert!(!paths.file(&n2).exists(), "archived files leave files/");
    let st: Value = c.get(s.url("/api/state")).send().await.unwrap().json().await.unwrap();
    let expired: Vec<Value> = st["chat"].as_array().unwrap().iter().flat_map(|l| l["expired"].as_array().cloned().unwrap_or_default()).collect();
    assert!(!expired.contains(&json!(n2)), "an archived file is not expired: {expired:?}");
    let d = c.get(s.url(&format!("/files/{}", urlenc(&n2)))).send().await.unwrap();
    assert!(d.status().is_success() && d.bytes().await.unwrap().to_vec() == pdf, "download restores it from the archive");
    assert!(paths.file(&n2).exists(), "restored in place");
    perch_core::uploads::restore(&paths, &format!("files/{n1}")).unwrap();

    // ------------------------------------------------ keep_file (the boss's tell/answer files)
    let outside = s.dir.path().join("my report.docx");
    std::fs::write(&outside, "docx bytes").unwrap();
    let (kp, kf) = keep_file(&paths, outside.to_str().unwrap()).unwrap();
    let ks = kp.to_string_lossy().into_owned();
    assert!(
        ks.starts_with(&format!("{}/f", paths.files_dir().display())) && ks.ends_with("-my_report.docx") && std::fs::read_to_string(&kp).unwrap() == "docx bytes" && mode(&kp) == 0o600,
        "keep_file copies into files/ ({})",
        kf.name
    );
    assert_eq!(keep_file(&paths, &p1).unwrap().0, paths.file(&n1), "keep_file keeps a file already in files/");
    let err = |p: &str| keep_file(&paths, p).err().unwrap_or_default();
    assert!(err("rel.md").contains("absolute"), "keep_file: relative path refused");
    assert!(err(s.dir.path().join("nope").to_str().unwrap()).contains("no such file"), "keep_file: missing file refused");
    assert!(err(s.dir.path().to_str().unwrap()).contains("not a regular file"), "keep_file: directory refused");
    std::fs::write(s.dir.path().join("big.bin"), vec![0u8; (64 << 10) + 1]).unwrap();
    assert!(err(s.dir.path().join("big.bin").to_str().unwrap()).contains("over the limit"), "keep_file: over the limit refused");
    assert_eq!(
        file_note(std::slice::from_ref(&ks)),
        format!("\n[file attached: {ks} (application/vnd.openxmlformats-officedocument.wordprocessingml.document, 10 B)]"),
        "file_note names path, type and size"
    );
    let long_in = format!("{}.xlsx", "x".repeat(200));
    let long_out = format!("{}.xlsx", "x".repeat(115));
    for (i, o) in [("a b\tc.pdf", "a_b_c.pdf"), ("C:\\Users\\x\\y.txt", "y.txt"), ("$(rm -rf).sh", "_rm_-rf_.sh"), ("...", "file"), (long_in.as_str(), long_out.as_str())] {
        assert!(safe_name(i) == o && is_valid_file_name(&format!("fabcdefgh12-{o}")), "safe_name {i:?} -> {}", safe_name(i));
    }
    s.stop().await;
}

/// encodeURIComponent.
fn urlenc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
