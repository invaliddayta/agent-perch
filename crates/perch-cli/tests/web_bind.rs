//! Port of TS `test/web-bind.ts`: boot without the Tailscale address. The dashboard must not crash
//! when PERCH_HOST cannot be bound yet: it serves 127.0.0.1 meanwhile and takes the address as
//! soon as it can. Stand-in for the missing address: 127.0.0.2, held by another listener first.
//! Plain HTTP only (the TS "front" variant needs a Tailscale TLS domain).
mod common;

use common::{TestEnv, http_get};
use std::time::Duration;

#[test]
fn waits_for_its_address() {
    let env = TestEnv::new("web-bind");
    let blocker =
        std::net::TcpListener::bind("127.0.0.2:0").expect("127.0.0.2 (Linux loopback /8)");
    let port = blocker.local_addr().unwrap().port();
    let p = port.to_string();
    let mut web = env.web_with(&[
        ("PERCH_HOST", "127.0.0.2"),
        ("PERCH_PORT", &p),
        ("PERCH_LOCAL_PORT", &p),
    ]);
    env.until("127.0.0.1 serves while 127.0.0.2 is taken", 15, || {
        http_get(port, "/api/state")
    });
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!web.exited(), "still running");
    assert!(
        web.log().contains("cannot listen on http://127.0.0.2"),
        "says it is waiting for the address: {}",
        web.log()
    );
    drop(blocker);
    env.until("takes 127.0.0.2 once it is free", 12, || {
        let ok = std::net::TcpStream::connect(("127.0.0.2", port)).is_ok();
        ok.then_some(())
    });
    let log = web.log();
    assert!(
        log.contains("listening on http://127.0.0.2:") && log.contains(" now"),
        "says so: {log}"
    );
}
