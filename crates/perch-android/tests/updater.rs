//! The self-updater against a fake perch: version check, SHA-256 verified download, the
//! PackageInstaller hand-over, the "Install unknown apps" note, install reports and results.

mod common;

use common::*;
use perch_android::util::hex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;

fn setup(
    installed: i64,
    apk: &[u8],
    sha: Option<String>,
) -> (
    Relay,
    Arc<FakeHost>,
    Arc<perch_android::Engine>,
    tempfile::TempDir,
) {
    let relay = Relay::start();
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(FakeHost::default());
    let e = engine_with(&relay, host.clone(), dir.path(), installed);
    let sha = sha.unwrap_or_else(|| hex(&Sha256::digest(apk)));
    {
        let mut s = relay.st.lock().unwrap();
        s.version = Some(
            json!({"versionCode": 40, "versionName": "0.40 (def5678)", "sha256": sha, "size": apk.len()}),
        );
        s.apk = apk.to_vec();
    }
    (relay, host, e, dir)
}

fn steps(relay: &Relay, n: usize) -> Vec<Value> {
    relay
        .wait_seen("api/app/install", n)
        .into_iter()
        .map(|s| s.body)
        .collect()
}

#[test]
fn verified_install_and_reports() {
    let apk = vec![0x50u8; 300_000];
    let (relay, host, e, _d) = setup(39, &apk, None);
    *host.can_install.lock().unwrap() = true;
    e.update_once(false).unwrap();
    let inst = host.ops("install");
    assert_eq!(inst.len(), 1);
    let path = inst[0]["path"].as_str().unwrap();
    assert_eq!(
        std::fs::read(path).unwrap(),
        apk,
        "the verified APK goes to the installer"
    );
    assert_eq!(inst[0]["size"], apk.len());
    assert_eq!(e.update_text(), "installing 0.40 (def5678)…");
    let r = steps(&relay, 1);
    assert_eq!(
        r[0],
        json!({"device": "Pixel 9 Pro, Android 16", "step": "committed", "code": 39, "version": "0.39 (abc1234)", "to": "0.40 (def5678)", "how": "auto", "msg": ""})
    );
    assert!(e.prefs_snapshot().update_check > 0);

    // the installer's answers
    e.call("visible", &json!({"visible": true}));
    assert_eq!(
        e.call(
            "installResult",
            &json!({"status": -1, "message": "null", "hasConfirm": true})
        ),
        json!({"action": "confirm"})
    );
    assert_eq!(e.update_text(), "update waits for your confirmation");
    e.call("visible", &json!({"visible": false}));
    let n = e.call("installResult", &json!({"status": -1, "hasConfirm": true}));
    assert_eq!(
        (n["action"].as_str(), n["title"].as_str()),
        (Some("note"), Some("perch update ready"))
    );
    assert_eq!(
        e.call("installResult", &json!({"status": 0})),
        json!({"action": "cancelNote", "id": 2})
    );
    assert_eq!(
        e.call(
            "installResult",
            &json!({"status": 3, "message": "INSTALL_FAILED_X"})
        ),
        json!({})
    );
    assert_eq!(e.update_text(), "update not installed: INSTALL_FAILED_X");
    let r = steps(&relay, 5);
    let names: Vec<&str> = r.iter().map(|x| x["step"].as_str().unwrap()).collect();
    for want in ["committed", "user-action", "installed", "failed"] {
        assert!(names.contains(&want), "{names:?}");
    }
    assert!(r.iter().any(|x| x["msg"] == "3: INSTALL_FAILED_X"));
    assert!(
        !std::path::Path::new(path).exists(),
        "the APK copy is removed after the result"
    );
}

#[test]
fn checksum_mismatch_never_installs() {
    let (_relay, host, e, _d) = setup(39, b"apk", Some("00".repeat(32)));
    *host.can_install.lock().unwrap() = true;
    assert_eq!(e.update_once(true).unwrap_err(), "checksum mismatch");
    assert!(host.ops("install").is_empty());
    assert!(!e.apk_path().exists());
    // through the threaded check, the failure is the settings line
    e.update_check(true, true);
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while e.update_text().is_empty() && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(e.update_text(), "update failed: checksum mismatch");
}

#[test]
fn permission_wait_and_up_to_date() {
    let (relay, host, e, _d) = setup(39, b"apk", None);
    e.update_once(true).unwrap();
    let notes = host.ops("note");
    assert_eq!(notes[0]["title"], "Allow perch to update itself");
    assert_eq!(notes[0]["tap"], "unknown-sources");
    assert_eq!(
        e.update_text(),
        "update 0.40 (def5678) waits for “Install unknown apps”"
    );
    let r = steps(&relay, 1);
    assert_eq!(
        (
            r[0]["step"].as_str(),
            r[0]["msg"].as_str(),
            r[0]["how"].as_str()
        ),
        (
            Some("no-permission"),
            Some("Install unknown apps is off"),
            Some("button")
        )
    );

    // in front: waits until the user leaves the app (unless asked)
    e.call("front", &json!({"delta": 1}));
    e.update_once(false).unwrap();
    assert_eq!(
        e.update_text(),
        "update 0.40 (def5678) installs when you leave the app"
    );
    e.call("front", &json!({"delta": -1}));

    let (r2, _h2, e2, _d2) = setup(40, b"apk", None);
    e2.update_once(false).unwrap();
    assert_eq!(e2.update_text(), "up to date (0.40 (abc1234))");
    // hourly: a second unforced check does not even ask
    e2.update_check(false, false);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(r2.seen("app/version").len(), 1);

    // a missing build: the error names the path
    relay.st.lock().unwrap().version = None;
    assert_eq!(e.update_once(true).unwrap_err(), "app/version: HTTP 404");
}
