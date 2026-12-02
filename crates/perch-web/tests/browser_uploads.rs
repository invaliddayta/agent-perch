//! New in the Rust rewrite (no TS counterpart): uploads through the real composer in the browser.
//! An image and a file are attached in the boss composer, sent, both appear in the chat, and both
//! download back byte-identical from the server; a file over `PERCH_UPLOAD_MAX` is refused in the
//! composer with the TS message (`<name> is <size>; files must be under <max>`), and the server
//! refuses the same upload with HTTP 413 and the TS message too. What the Android app hands over
//! from the share sheet lands in the same composer.

mod browser;
use browser::*;
use std::io::Write as _;

const MAX: u64 = 100_000;

/// A real (tiny) RGB PNG, so the browser decodes it and keeps its bytes (no re-encode under 1568 px).
fn png(w: u32, h: u32) -> Vec<u8> {
    fn crc(data: &[u8]) -> u32 {
        let mut c = 0xffff_ffffu32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
            }
        }
        !c
    }
    fn chunk(out: &mut Vec<u8>, ty: &[u8], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut t = ty.to_vec();
        t.extend_from_slice(data);
        out.extend_from_slice(&t);
        out.extend_from_slice(&crc(&t).to_be_bytes());
    }
    let mut raw = Vec::new();
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            raw.extend_from_slice(&[(x * 255 / w) as u8, (y * 255 / h) as u8, 128]);
        }
    }
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(&raw).unwrap();
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z.finish().unwrap());
    chunk(&mut out, b"IEND", &[]);
    out
}

fn pseudo_random(n: usize, seed: u32) -> Vec<u8> {
    let mut x = seed;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

#[test]
#[ignore = "browser: run with scripts/run-tests.sh --browser"]
fn composer_uploads_roundtrip_and_limit() {
    let sock = isolate(&[]);
    need_browser!();
    let dist = dist();
    let root = short_tmp("up");
    let home = root.path().join("home");
    let _tmux = Tmux::new(&sock, &["boss"]);
    worker(&home, "boss", "idle", "Synthetic boss");
    let mut cfg = config(&home);
    cfg.upload_max = MAX;
    let srv = Server::start(&home, &dist, 0, cfg);
    assert_eq!(srv.state()["uploadMax"], MAX);

    let b = Browser::new("up", &[]);
    let img = png(24, 16);
    let data = pseudo_random(20_000, 7);
    let big = pseudo_random(150_000, 9);
    let (img_p, data_p, big_p) = (b.tmp().join("shot.png"), b.tmp().join("notes.bin"), b.tmp().join("big.bin"));
    std::fs::write(&img_p, &img).unwrap();
    std::fs::write(&data_p, &data).unwrap();
    std::fs::write(&big_p, &big).unwrap();

    b.viewport(1360, 900);
    b.open(&srv.url("/#/overview"));
    b.open(&srv.url("/#/overview"));
    let form = ".dock .composer";
    b.wait(&format!("!!document.querySelector('{form} textarea') && document.querySelector('{form} textarea').placeholder === 'Message the boss'"));

    // Over the limit: refused in the composer with the TS message; nothing is attached.
    b.ab(&["upload", &format!("{form} input[type=file]"), big_p.to_str().unwrap()]);
    b.wait(&format!("document.querySelector('{form} .err')?.textContent === 'big.bin is 150 kB; files must be under 100 kB'"));
    assert!(b.js_bool(&format!("!document.querySelector('{form} .pfile')")));
    // The server refuses it the same way (the composer never sends it; a direct POST does).
    let r = b.js(
        "(async () => { const r = await fetch('/api/upload?name=big.bin', { method: 'POST', body: new Uint8Array(150000) }); return [r.status, await r.text()]; })()",
    );
    assert_eq!(r[0], 413, "{r}");
    let body: serde_json::Value = serde_json::from_str(r[1].as_str().unwrap()).unwrap();
    assert_eq!(body["error"], "files must be under 100 kB", "{body}");
    assert!(std::fs::read_dir(home.join("files")).map(|d| d.count()).unwrap_or(0) == 0, "no partial upload kept");
    eprintln!("✓ over PERCH_UPLOAD_MAX: composer and server refuse with the TS message, nothing stored");

    // An image and a file in one message.
    b.ab(&["upload", &format!("{form} input[type=file]"), img_p.to_str().unwrap(), data_p.to_str().unwrap()]);
    b.wait(&format!("!!document.querySelector('{form} .pfile') && !!document.querySelector('{form} .pimg:not(.wait)')"));
    b.wait(&format!("!document.querySelector('{form} .err')"));
    b.ab(&["fill", &format!("{form} textarea"), "Two attachments"]);
    b.wait(&format!("!document.querySelector('{form} .sendbtn').disabled"));
    b.click(&format!("{form} .sendbtn"));
    b.wait_ms(
        "[...document.querySelectorAll('.msg.user')].some(m => m.textContent.includes('Two attachments') && m.querySelector('.thumb img') && m.querySelector('a.flink'))",
        20_000,
    );
    // The composer is empty again.
    b.wait(&format!("document.querySelector('{form} textarea').value === '' && !document.querySelector('{form} .pfile, {form} .pimg')"));

    let links = b.js(
        "(() => { const m = [...document.querySelectorAll('.msg.user')].find(m => m.textContent.includes('Two attachments'));
            return { img: m.querySelector('.thumb img').getAttribute('src'), file: m.querySelector('a.flink').getAttribute('href'),
                     name: m.querySelector('a.flink .nm').textContent, dl: m.querySelector('a.flink').getAttribute('download') }; })()",
    );
    assert_eq!(links["name"], "notes.bin", "{links}");
    assert_eq!(links["dl"], "notes.bin", "{links}");
    // Downloaded back, from the page (same origin, as a user would) and directly: byte-identical.
    let (st, hs, got) = srv.get(links["file"].as_str().unwrap());
    assert_eq!(st, 200);
    assert!(header(&hs, "content-disposition").contains("attachment"), "{hs:?}");
    assert_eq!(got, data, "file downloads back byte-identical");
    let (st, _, got) = srv.get(links["img"].as_str().unwrap());
    assert_eq!(st, 200);
    assert_eq!(got, img, "image is stored and served byte-identical");
    let page_sum = b.js(&format!(
        "(async () => {{ const b = new Uint8Array(await (await fetch({})).arrayBuffer()); let s = 0; for (const x of b) s = (s * 31 + x) >>> 0; return [b.length, s]; }})()",
        js_str(links["file"].as_str().unwrap())
    ));
    let sum = data.iter().fold(0u32, |s, &x| s.wrapping_mul(31).wrapping_add(x as u32));
    assert_eq!(page_sum, serde_json::json!([data.len(), sum]), "the page downloads the same bytes");
    // The chat line on disk names both.
    let chat = std::fs::read_to_string(home.join("chat.jsonl")).unwrap();
    let line: serde_json::Value = serde_json::from_str(chat.lines().last().unwrap()).unwrap();
    assert_eq!(line["text"], "Two attachments");
    assert_eq!(line["images"].as_array().map(Vec::len), Some(1), "{line}");
    assert_eq!(line["files"].as_array().map(Vec::len), Some(1), "{line}");
    assert!(b.page_errors().is_empty(), "{:?}", b.page_errors());
    eprintln!("✓ image + file sent from the composer, both in the chat, both download byte-identical");

    // Multi-select: 3 images + 1 PDF in a single picker selection.
    assert!(b.js_bool(&format!("document.querySelector('{form} input[type=file]').multiple === true")));
    let img1 = png(20, 14);
    let img2 = png(22, 18);
    let img3 = png(16, 20);
    let pdf = b"%PDF-1.4\n1 0 obj <<>> endobj\ntrailer <<>>\n%%EOF\n".to_vec();
    let (p1, p2, p3, pdf_p) = (
        b.tmp().join("a.png"),
        b.tmp().join("b.png"),
        b.tmp().join("c.png"),
        b.tmp().join("spec.pdf"),
    );
    std::fs::write(&p1, &img1).unwrap();
    std::fs::write(&p2, &img2).unwrap();
    std::fs::write(&p3, &img3).unwrap();
    std::fs::write(&pdf_p, &pdf).unwrap();
    b.ab(&[
        "upload",
        &format!("{form} input[type=file]"),
        p1.to_str().unwrap(),
        p2.to_str().unwrap(),
        p3.to_str().unwrap(),
        pdf_p.to_str().unwrap(),
    ]);
    b.wait(&format!(
        "document.querySelectorAll('{form} .pimg:not(.wait)').length === 3 && document.querySelectorAll('{form} .pfile').length === 1"
    ));
    b.ab(&["fill", &format!("{form} textarea"), "Four attachments"]);
    b.wait(&format!("!document.querySelector('{form} .sendbtn').disabled"));
    b.click(&format!("{form} .sendbtn"));
    b.wait_ms(
        "[...document.querySelectorAll('.msg.user')].some(m => m.textContent.includes('Four attachments') && m.querySelectorAll('.thumb img').length === 3 && m.querySelectorAll('a.flink').length === 1)",
        20_000,
    );
    let chat = std::fs::read_to_string(home.join("chat.jsonl")).unwrap();
    let line: serde_json::Value = serde_json::from_str(chat.lines().last().unwrap()).unwrap();
    assert_eq!(line["text"], "Four attachments");
    assert_eq!(line["images"].as_array().map(Vec::len), Some(3), "{line}");
    assert_eq!(line["files"].as_array().map(Vec::len), Some(1), "{line}");
    assert!(b.page_errors().is_empty(), "{:?}", b.page_errors());
    eprintln!("✓ multi-select 3 images + 1 PDF sent in one go and stored on disk");

    // Android's share sheet: the app tells the page (`perchShared()`), the page takes the share
    // once (`perchApp.shared()`) and the boss composer holds the link and the files, ready to send.
    b.viewport(390, 844);
    b.open(&srv.url("/#/overview"));
    b.wait("!!document.querySelector('.view.overview') && typeof window.perchShared === 'function'");
    let bytes = |v: &[u8]| serde_json::to_string(v).unwrap();
    b.js(&format!(
        "(() => {{ const mk = (a, type) => URL.createObjectURL(new Blob([new Uint8Array(a)], {{ type }}));
            const shared = {{ text: 'A page\\nhttps://example.org/a', files: [
                {{ url: mk({}, 'image/png'), name: 'Screenshot_1.png', type: 'image/png' }},
                {{ url: mk({}, 'image/png'), name: 'Screenshot_2.png', type: 'image/png' }},
                {{ url: mk({}, 'image/png'), name: 'Screenshot_3.png', type: 'image/png' }},
                {{ url: mk({}, 'application/pdf'), name: 'spec.pdf', type: 'application/pdf' }}] }};
            let n = 0;
            window.perchApp = {{ shared: () => JSON.stringify(n++ ? {{ text: '', files: [] }} : shared) }};
            window.perchShared(); window.perchShared(); return true; }})()",
        bytes(&img1), bytes(&img2), bytes(&img3), bytes(&pdf)
    ));
    let form = ".view.chat .composer";
    b.wait(&format!(
        "location.hash === '#/boss' && document.querySelector('{form} textarea')?.value === 'A page\\nhttps://example.org/a' && document.querySelectorAll('{form} .pimg:not(.wait)').length === 3 && document.querySelectorAll('{form} .pfile').length === 1 && document.querySelector('{form} .pfile').textContent.includes('spec.pdf')"
    ));
    assert!(b.js_bool(&format!("!document.querySelector('{form} .err')")));
    b.wait(&format!("!document.querySelector('{form} .sendbtn').disabled"));
    b.click(&format!("{form} .sendbtn"));
    b.wait_ms(
        "[...document.querySelectorAll('.msg.user')].some(m => m.textContent.includes('https://example.org/a') && m.querySelectorAll('.thumb img').length === 3 && m.querySelectorAll('a.flink').length === 1)",
        20_000,
    );
    let chat = std::fs::read_to_string(home.join("chat.jsonl")).unwrap();
    let line: serde_json::Value = serde_json::from_str(chat.lines().last().unwrap()).unwrap();
    assert_eq!(line["text"], "A page\nhttps://example.org/a");
    assert_eq!(line["images"].as_array().map(Vec::len), Some(3), "{line}");
    assert_eq!(line["files"].as_array().map(Vec::len), Some(1), "{line}");
    assert!(b.page_errors().is_empty(), "{:?}", b.page_errors());
    eprintln!("✓ shared from another app: link + 3 images + 1 PDF land in the boss composer once and send");
}
