//! Port of `test/e2e-sw.ts`: the app shell. perch serves its service worker, manifest and icons;
//! a page opened in a browser comes under perch's worker; with the server gone the app shows
//! perch's offline page instead of the browser's error page; back up, the app loads again.
//! Headless Chrome via agent-browser, real Rust server + real WASM dist, throwaway PERCH_HOME.

mod browser;
use browser::*;

#[test]
#[ignore = "browser: run with scripts/run-tests.sh --browser"]
fn service_worker_and_offline_page() {
    isolate(&[]);
    need_browser!();
    let dist = dist();
    let root = short_tmp("sw");
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let port = free_port();
    let mut srv = Server::start(&home, &dist, port, config(&home));
    let origin = srv.url("");

    // 1. perch serves the app shell.
    for (path, ty) in [
        ("/sw.js", "javascript"),
        ("/manifest.webmanifest", "manifest"),
        ("/icon-192.png", "png"),
        ("/icon-maskable-512.png", "png"),
        ("/apple-touch-icon.png", "png"),
    ] {
        let (st, hs, _) = srv.get(path);
        assert!(st == 200 && header(&hs, "content-type").contains(ty), "{path}: {st} {}", header(&hs, "content-type"));
    }
    let (_, _, m) = srv.get("/manifest.webmanifest");
    let m: serde_json::Value = serde_json::from_slice(&m).unwrap();
    assert!(m["id"] == "/" && m["start_url"] == "/" && m["scope"] == "/", "manifest identity: {m}");
    eprintln!("✓ manifest: id \"/\", start_url \"/\", scope \"/\", name {}", m["name"]);

    // 2. A page opened in a browser comes under perch's worker.
    let b = Browser::new("sw", &[]);
    b.viewport(390, 844);
    b.open(&format!("{origin}/"));
    b.open(&format!("{origin}/")); // a fresh session's first page can come up broken
    b.wait("document.title === 'perch' && !!document.querySelector('.app')");
    b.wait_ms(
        "String(navigator.serviceWorker.controller?.scriptURL ?? '').endsWith('/sw.js') && navigator.serviceWorker.controller.state === 'activated'",
        20_000,
    );
    assert!(b.page_errors().is_empty(), "page errors: {:?}", b.page_errors());
    eprintln!("✓ the page loads, and perch's worker controls it");

    // 3. Server gone: the app says so instead of the browser's error page.
    srv.stop();
    wait_for("server down", 10, || std::net::TcpStream::connect(srv.addr).is_err());
    let host = hostname();
    b.open(&format!("{origin}/"));
    b.until("offline page", 20, || {
        b.try_js("document.body.innerText").ok().and_then(|v| v.as_str().map(|t| t.contains(&format!("perch can't reach {host}")))) == Some(true)
    });
    eprintln!("✓ with {host} unreachable the app shows perch's offline page");

    // 4. Back up on the same address: Try again loads the app (not the offline page).
    let _srv2 = Server::start(&home, &dist, port, config(&home));
    b.click("button");
    b.wait("!!document.querySelector('.app')");
    eprintln!("✓ back up, Try again loads the app");
    eprintln!("PASS");
}
