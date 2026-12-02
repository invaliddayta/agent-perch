//! Port of `test/spend.test.ts` (`96f524f`) plus Tokio index runner & deadline tests.

use perch_core::fs_util::now_ms;
use perch_core::paths::Paths;
use perch_spend::{
    IndexedSpend, SpendIndexStatus, SpendOwner, SpendReply, SpendService, UpdateFn,
};
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

fn boss_owner() -> SpendOwner {
    SpendOwner {
        name: "boss".to_string(),
        session_file: Some("/fixture/boss.jsonl".to_string()),
        node: None,
        offline: None,
        source_path: None,
    }
}

fn mirror_owner(offline: Option<bool>) -> SpendOwner {
    SpendOwner {
        name: "ended-worker".to_string(),
        session_file: Some("/mirror/worker.jsonl".to_string()),
        node: Some("laptop".to_string()),
        offline,
        source_path: None,
    }
}

fn sample(at: u64) -> IndexedSpend {
    IndexedSpend {
        usd: 9.5,
        missing: 0,
        pending: 0,
        stale_inputs: 0,
        mirrors: 1,
        offline: 0,
        at,
        owners: Default::default(),
    }
}

#[tokio::test]
async fn generation_compatible_publication_and_mirrors_partial() {
    let emit: Arc<Mutex<Option<UpdateFn>>> = Arc::new(Mutex::new(None));
    let changes = Arc::new(AtomicUsize::new(0));
    let canceled = Arc::new(AtomicUsize::new(0));

    let emit_c = Arc::clone(&emit);
    let canceled_c = Arc::clone(&canceled);
    let changes_c = Arc::clone(&changes);

    let service = SpendService::with_default_timeout(
        move |_roster, update| {
            *emit_c.lock().unwrap() = Some(update);
            let c = Arc::clone(&canceled_c);
            Box::new(move || {
                c.fetch_add(1, Ordering::SeqCst);
            })
        },
        move || {
            changes_c.fetch_add(1, Ordering::SeqCst);
        },
    );

    let all = vec![boss_owner(), mirror_owner(None)];
    service.refresh(all.clone());

    assert_eq!(service.snapshot(&all).usd, None);
    assert_eq!(service.snapshot(&all).index, SpendIndexStatus::Scanning);

    let update = emit.lock().unwrap().clone().unwrap();
    update(SpendReply::Result(Some(sample(now_ms()))));

    assert_eq!(service.snapshot(&all).index, SpendIndexStatus::Partial);
    assert_eq!(service.snapshot(&all).usd, Some(9.5));

    let with_offline = vec![boss_owner(), mirror_owner(Some(true))];
    assert_eq!(service.snapshot(&with_offline).offline, 1);
    assert_eq!(service.snapshot(&with_offline).usd, Some(9.5));

    assert_eq!(service.snapshot(&[boss_owner()]).usd, None);
    assert_eq!(changes.load(Ordering::SeqCst), 1);
    assert_eq!(canceled.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn heartbeats_keep_scan_alive_watchdog_terminates_stalls_ignores_late_then_recovers() {
    let emit: Arc<Mutex<Option<UpdateFn>>> = Arc::new(Mutex::new(None));
    let canceled = Arc::new(AtomicUsize::new(0));

    let emit_c = Arc::clone(&emit);
    let canceled_c = Arc::clone(&canceled);

    let service = SpendService::new(
        move |_roster, update| {
            *emit_c.lock().unwrap() = Some(update);
            let c = Arc::clone(&canceled_c);
            Box::new(move || {
                c.fetch_add(1, Ordering::SeqCst);
            })
        },
        || {},
        Duration::from_millis(40),
    );

    let boss = vec![boss_owner()];
    service.refresh(boss.clone());
    let u1 = emit.lock().unwrap().clone().unwrap();
    let mut s1 = sample(now_ms());
    s1.mirrors = 0;
    u1(SpendReply::Result(Some(s1)));

    service.refresh(boss.clone());
    let u2 = emit.lock().unwrap().clone().unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    u2(SpendReply::Progress);
    assert_eq!(service.snapshot(&boss).index, SpendIndexStatus::Ready);

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(service.snapshot(&boss).index, SpendIndexStatus::Unavailable);
    assert_eq!(service.snapshot(&boss).usd, Some(9.5));
    assert_eq!(canceled.load(Ordering::SeqCst), 2);

    // Late result from stalled attempt is ignored.
    let mut late = sample(now_ms());
    late.usd = 999.0;
    u2(SpendReply::Result(Some(late)));
    assert_eq!(service.snapshot(&boss).usd, Some(9.5));

    // Wait past first exponential backoff (500 * 2^1 = 1000ms).
    tokio::time::sleep(Duration::from_millis(1050)).await;
    service.refresh(boss.clone());
    let u3 = emit.lock().unwrap().clone().unwrap();
    let mut s3 = sample(now_ms() - 61_000);
    s3.mirrors = 0;
    s3.usd = 10.0;
    u3(SpendReply::Result(Some(s3)));

    assert_eq!(service.snapshot(&boss).index, SpendIndexStatus::Stale);
    assert_eq!(service.snapshot(&boss).usd, Some(10.0));
    assert_eq!(canceled.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn deadline_terminates_continuously_heartbeating_scan() {
    let emit: Arc<Mutex<Option<UpdateFn>>> = Arc::new(Mutex::new(None));
    let canceled = Arc::new(AtomicUsize::new(0));
    let emit_c = Arc::clone(&emit);
    let canceled_c = Arc::clone(&canceled);

    let service = SpendService::with_options(
        Arc::new(move |_roster, update| {
            *emit_c.lock().unwrap() = Some(update);
            let c = Arc::clone(&canceled_c);
            Box::new(move || {
                c.fetch_add(1, Ordering::SeqCst);
            })
        }),
        Arc::new(|| {}),
        Duration::from_millis(60),
        Duration::from_millis(90),
        Arc::new(now_ms),
    );

    let boss = vec![boss_owner()];
    service.refresh(boss.clone());
    let u = emit.lock().unwrap().clone().unwrap();
    // Heartbeat every 30ms so watchdog alone would never fire, but 90ms deadline must fire.
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(30)).await;
        u(SpendReply::Progress);
    }
    assert_eq!(service.snapshot(&boss).index, SpendIndexStatus::Unavailable);
    assert_eq!(canceled.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn tokio_index_service_scans_real_fixture() {
    let dir = TempDir::new().unwrap();
    let paths = Paths::new(dir.path());
    let sess_dir = paths.session_dir("boss");
    fs::create_dir_all(&sess_dir).unwrap();
    let sess_file = sess_dir.join("boss.jsonl");
    let content = format!(
        "{}\n{}\n",
        serde_json::json!({"id": "11111111-1111-1111-1111-111111111111", "type": "session"}),
        serde_json::json!({"id": "a1", "timestamp": "2026-01-01T00:00:00.000Z", "type": "message", "message": {"role": "assistant", "usage": {"cost": {"total": 4.25}}}})
    );
    fs::write(&sess_file, content).unwrap();

    let notify = Arc::new(tokio::sync::Notify::new());
    let notify_c = Arc::clone(&notify);
    let service = SpendService::with_tokio_index(
        paths,
        dir.path().join("spend-index.json"),
        move || notify_c.notify_one(),
    );

    let roster = vec![SpendOwner {
        name: "boss".to_string(),
        session_file: Some(sess_file.to_string_lossy().into_owned()),
        node: None,
        offline: None,
        source_path: None,
    }];
    service.refresh(roster.clone());
    tokio::time::timeout(Duration::from_secs(5), notify.notified())
        .await
        .expect("background scan should complete");

    let snap = service.snapshot(&roster);
    assert_eq!(snap.index, SpendIndexStatus::Ready);
    assert_eq!(snap.usd, Some(4.25));
    assert_eq!(snap.missing, 0);
}
