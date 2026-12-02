//! Full port of all tests from `test/spend-index.test.ts` (`96f524f`) plus edge-case tests.

use perch_core::paths::Paths;
use perch_spend::{
    native_charges, Charge, ChargeKind, IndexedSpend, NativeSession, SpendIndex, SpendIndexStatus,
    SpendOwner, SpendReply, SpendService,
};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tempfile::TempDir;

const DATE: &str = "2026-01-01T00:00:00.000Z";

fn fixture_dir() -> TempDir {
    tempfile::Builder::new()
        .prefix("perch-spend-index-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn sid(n: u32) -> String {
    format!("11111111-1111-1111-1111-11111111111{n}")
}

fn lines(rows: &[Value]) -> String {
    let mut out = String::new();
    for r in rows {
        out.push_str(&serde_json::to_string(r).unwrap());
        out.push('\n');
    }
    out
}

fn header(i: u32, parent_session: Option<&str>) -> Value {
    match parent_session {
        Some(p) => json!({ "id": sid(i), "type": "session", "parentSession": p }),
        None => json!({ "id": sid(i), "type": "session" }),
    }
}

fn warm(id: &str, total: f64) -> Value {
    json!({
        "kind": "cache_warm",
        "id": id,
        "timestamp": DATE,
        "usage": { "cost": { "total": total } },
        "type": "usage"
    })
}

fn compact(id: &str, total: f64) -> Value {
    json!({
        "id": id,
        "timestamp": DATE,
        "summary": "private fixture text",
        "type": "compaction",
        "usage": { "cost": { "total": total } }
    })
}

fn assistant(id: &str, total: f64) -> Value {
    json!({
        "id": id,
        "timestamp": DATE,
        "message": { "role": "assistant", "usage": { "cost": { "total": total } } },
        "type": "message"
    })
}

#[derive(Debug, PartialEq)]
struct Totals {
    usd: f64,
    missing: usize,
    pending: usize,
    mirrors: usize,
    offline: usize,
}

fn totals(res: &IndexedSpend) -> Totals {
    assert_eq!(res.stale_inputs, 0, "expected stale_inputs == 0");
    Totals {
        usd: res.usd,
        missing: res.missing,
        pending: res.pending,
        mirrors: res.mirrors,
        offline: res.offline,
    }
}

fn make_owner(paths: &Paths, name: &str) -> SpendOwner {
    let dir = paths.session_dir(name);
    fs::create_dir_all(&dir).unwrap();
    SpendOwner {
        name: name.to_string(),
        session_file: Some(dir.join(format!("{name}.jsonl")).to_string_lossy().into_owned()),
        node: None,
        offline: None,
        source_path: None,
    }
}

fn make_owner_ext(
    paths: &Paths,
    name: &str,
    node: Option<&str>,
    offline: Option<bool>,
    source_path: Option<&str>,
) -> SpendOwner {
    let mut o = make_owner(paths, name);
    o.node = node.map(str::to_string);
    o.offline = offline;
    o.source_path = source_path.map(str::to_string);
    o
}

fn write_manifest(paths: &Paths, a: &SpendOwner, filename: &str, content: &Value) -> PathBuf {
    let dir = paths.session_dir(&a.name).join("subagent-artifacts");
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join(filename);
    fs::write(&file, serde_json::to_string(content).unwrap()).unwrap();
    file
}

fn meta(parent: u32, amount: f64, child: Option<u32>) -> Value {
    let mut obj = json!({
        "runId": "run",
        "parentSessionId": sid(parent),
        "usage": { "cost": amount }
    });
    if let Some(c) = child {
        obj["sessionId"] = Value::String(sid(c));
    }
    obj
}

fn nested(parent: &SpendOwner, rel: &str) -> PathBuf {
    let sf = parent.session_file.as_deref().unwrap();
    let stem = sf.strip_suffix(".jsonl").unwrap();
    let path = Path::new(stem).join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    path
}

fn append_str(path: &str, s: &str) {
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(s.as_bytes()).unwrap();
}

fn set_mtime(path: &str, sec: i64, nsec: i64) {
    use std::ffi::CString;
    let cpath = CString::new(path).unwrap();
    let times = [
        libc::timespec {
            tv_sec: sec,
            tv_nsec: nsec,
        },
        libc::timespec {
            tv_sec: sec,
            tv_nsec: nsec,
        },
    ];
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, cpath.as_ptr(), times.as_ptr(), 0) };
    assert_eq!(rc, 0, "utimensat failed");
}

#[tokio::test]
async fn test_01_review_repro_9_50_fork_compaction_assistant_and_no_trailing_newline() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let a = make_owner(&paths, "boss");
    let b = make_owner(&paths, "fork");

    let initial = [assistant("initial", 6.0), compact("compact", 0.5)];
    fs::write(
        a.session_file.as_deref().unwrap(),
        lines(&[header(1, None), initial[0].clone(), initial[1].clone()]),
    )
    .unwrap();
    fs::write(
        b.session_file.as_deref().unwrap(),
        lines(&[
            header(2, a.session_file.as_deref()),
            initial[0].clone(),
            initial[1].clone(),
            assistant("new", 3.0),
        ]),
    )
    .unwrap();

    let cache_path = tmp.path().join("idx.json");
    let mut idx = SpendIndex::with_options(paths, &cache_path, 0, Box::new(|| {}));
    assert_eq!(
        totals(&idx.scan(&[]).await),
        Totals {
            usd: 0.0,
            missing: 0,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );
    assert_eq!(
        totals(&idx.scan(&[a.clone(), b.clone()]).await),
        Totals {
            usd: 9.5,
            missing: 0,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );
    append_str(
        a.session_file.as_deref().unwrap(),
        &serde_json::to_string(&warm("warm", 0.25)).unwrap(),
    );
    assert_eq!(
        totals(&idx.scan(&[a, b]).await),
        Totals {
            usd: 9.75,
            missing: 0,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );
    let cache = fs::read_to_string(&cache_path).unwrap();
    assert!(!cache.contains("private fixture text"));
}

#[tokio::test]
async fn test_02_mirrors_custom_remote_alias_native_child_manifest_precedence_and_ambiguous() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());

    let boss = make_owner(&paths, "boss");
    let fork = make_owner(&paths, "fork");
    let mirror = make_owner_ext(
        &paths,
        "mirror",
        Some("laptop"),
        Some(true),
        Some("/node/custom.jsonl"),
    );
    let mirrored_fork = make_owner_ext(&paths, "mirrored-fork", Some("laptop"), Some(true), None);
    let no_log = make_owner_ext(&paths, "ended-offline", Some("laptop"), Some(true), None);

    fs::write(
        boss.session_file.as_deref().unwrap(),
        lines(&[header(1, None), assistant("shared", 5.0), compact("compact", 0.5)]),
    )
    .unwrap();
    fs::write(
        fork.session_file.as_deref().unwrap(),
        lines(&[
            header(2, boss.session_file.as_deref()),
            assistant("shared", 5.0),
            assistant("fork", 3.0),
        ]),
    )
    .unwrap();
    fs::write(
        mirror.session_file.as_deref().unwrap(),
        lines(&[
            header(1, None),
            assistant("shared", 9.0),
            assistant("stale-deleted", 100.0),
        ]),
    )
    .unwrap();
    fs::write(
        mirrored_fork.session_file.as_deref().unwrap(),
        format!(
            "{}{}",
            lines(&[
                header(2, Some("/node/custom.jsonl")),
                assistant("shared", 9.0),
                assistant("fork", 3.0),
            ]),
            "{\"type\":"
        ),
    )
    .unwrap();
    fs::write(
        paths.session_dir("boss").join("child.jsonl"),
        lines(&[
            header(3, boss.session_file.as_deref()),
            assistant("child", 2.0),
            warm("warm", 0.25),
        ]),
    )
    .unwrap();
    fs::write(
        paths.session_dir("boss").join("unrelated.jsonl"),
        lines(&[header(4, None), assistant("ignored", 99.0)]),
    )
    .unwrap();

    write_manifest(&paths, &boss, "run_child_meta.json", &meta(1, 2.0, Some(3)));
    write_manifest(&paths, &boss, "run_ambiguous_meta.json", &meta(1, 999.0, None));
    write_manifest(&paths, &boss, "run_external_meta.json", &meta(1, 4.0, Some(6)));
    write_manifest(&paths, &mirror, "run_external_meta.json", &meta(1, 4.0, Some(6)));
    write_manifest(&paths, &boss, "run_foreign_meta.json", &meta(4, 999.0, None));

    let mut idx =
        SpendIndex::with_options(paths.clone(), tmp.path().join("index.json"), 0, Box::new(|| {}));
    let a = idx
        .scan(&[
            boss.clone(),
            fork.clone(),
            mirror,
            mirrored_fork,
            no_log,
        ])
        .await;
    assert_eq!(
        totals(&a),
        Totals {
            usd: 14.75,
            missing: 2,
            pending: 1,
            mirrors: 3,
            offline: 3
        }
    );

    // Without parent native log, don't pretend a retained fork's inherited calls are unique.
    fs::remove_file(boss.session_file.as_deref().unwrap()).unwrap();
    let mut idx2 =
        SpendIndex::with_options(paths.clone(), tmp.path().join("other.json"), 0, Box::new(|| {}));
    let missing_res = idx2.scan(&[boss, fork]).await;
    assert_eq!(
        totals(&missing_res),
        Totals {
            usd: 0.0,
            missing: 2,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );

    let online = make_owner_ext(
        &paths,
        "online-mirror",
        Some("laptop"),
        None,
        Some("/node/custom2.jsonl"),
    );
    fs::write(
        online.session_file.as_deref().unwrap(),
        lines(&[header(8, None), assistant("base", 1.0)]),
    )
    .unwrap();
    let online_fork = make_owner_ext(&paths, "online-fork", Some("laptop"), None, None);
    fs::write(
        online_fork.session_file.as_deref().unwrap(),
        lines(&[
            header(9, Some("/node/custom2.jsonl")),
            assistant("base", 1.0),
            assistant("extra", 2.0),
        ]),
    )
    .unwrap();
    let different_node = make_owner_ext(
        &paths,
        "other-node",
        Some("other"),
        None,
        Some("/node/custom2.jsonl"),
    );
    fs::write(
        different_node.session_file.as_deref().unwrap(),
        lines(&[header(7, None), assistant("base", 10.0)]),
    )
    .unwrap();

    let mut idx3 = SpendIndex::with_options(
        paths,
        tmp.path().join("aliases.json"),
        0,
        Box::new(|| {}),
    );
    assert_eq!(
        totals(&idx3.scan(&[online, online_fork, different_node]).await),
        Totals {
            usd: 13.0,
            missing: 0,
            pending: 0,
            mirrors: 3,
            offline: 0
        }
    );
}

#[tokio::test]
async fn test_03_renamed_adopted_child_counted_once_by_header_neighbors_excluded() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let boss = make_owner(&paths, "boss");
    let external = tmp.path().join("standalone");
    fs::create_dir_all(&external).unwrap();
    let session_file = external.join("renamed.jsonl");

    fs::write(
        boss.session_file.as_deref().unwrap(),
        lines(&[header(1, None), assistant("parent", 6.0)]),
    )
    .unwrap();
    fs::write(
        &session_file,
        lines(&[
            header(2, boss.session_file.as_deref()),
            assistant("parent", 6.0),
            assistant("child", 2.0),
        ]),
    )
    .unwrap();
    fs::write(
        external.join("neighbor.jsonl"),
        lines(&[
            header(3, boss.session_file.as_deref()),
            assistant("foreign", 999.0),
        ]),
    )
    .unwrap();
    write_manifest(&paths, &boss, "run_linked_meta.json", &meta(1, 2.0, Some(2)));

    let mut idx =
        SpendIndex::with_options(paths, tmp.path().join("idx.json"), 0, Box::new(|| {}));
    let adopted = SpendOwner {
        name: "adopted".to_string(),
        session_file: Some(session_file.to_string_lossy().into_owned()),
        node: None,
        offline: None,
        source_path: None,
    };
    assert_eq!(
        totals(&idx.scan(&[boss, adopted]).await),
        Totals {
            usd: 8.0,
            missing: 0,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );
}

#[tokio::test]
async fn test_04_middle_rewrite_grow_with_same_head_tail_restart_partial_and_rotation() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let boss = make_owner(&paths, "boss");
    let file = boss.session_file.as_deref().unwrap();
    let cache = tmp.path().join("index.json");

    let pad = json!({
        "type": "message",
        "message": { "role": "toolResult", "content": "x".repeat(4096) }
    });
    let initial = lines(&[header(1, None), pad.clone(), compact("middle", 1.0), pad.clone()]);
    fs::write(file, &initial).unwrap();

    let mut first = SpendIndex::with_options(paths.clone(), &cache, 0, Box::new(|| {}));
    assert_eq!(first.scan(std::slice::from_ref(&boss)).await.usd, 1.0);
    assert_eq!(first.bytes_read, initial.len() as u64);

    let mut restarted = SpendIndex::with_options(paths.clone(), &cache, 0, Box::new(|| {}));
    assert_eq!(restarted.scan(std::slice::from_ref(&boss)).await.usd, 1.0);
    assert_eq!(restarted.bytes_read, 0);

    let old_meta = fs::metadata(file).unwrap();
    let grown = lines(&[
        header(1, None),
        pad.clone(),
        compact("middle", 2.0),
        pad,
        warm("new", 4.0),
    ]);
    assert_eq!(&grown[..256], &initial[..256]);
    assert_eq!(
        &grown[initial.len() - 1024..initial.len()],
        &initial[initial.len() - 1024..]
    );
    fs::write(file, &grown).unwrap();
    set_mtime(file, old_meta.mtime(), old_meta.mtime_nsec());

    let mut after_restart = SpendIndex::with_options(paths, &cache, 0, Box::new(|| {}));
    assert_eq!(after_restart.scan(std::slice::from_ref(&boss)).await.usd, 6.0);
    assert_eq!(after_restart.bytes_read, grown.len() as u64);

    append_str(file, "{\"type\":");
    assert_eq!(
        totals(&after_restart.scan(std::slice::from_ref(&boss)).await),
        Totals {
            usd: 6.0,
            missing: 0,
            pending: 1,
            mirrors: 0,
            offline: 0
        }
    );

    fs::write(file, lines(&[header(1, None), compact("truncated", 3.0)])).unwrap();
    assert_eq!(after_restart.scan(std::slice::from_ref(&boss)).await.usd, 3.0);

    let next_file = format!("{file}.next");
    fs::write(&next_file, lines(&[header(1, None), warm("rotated", 8.0)])).unwrap();
    fs::rename(&next_file, file).unwrap();
    assert_eq!(after_restart.scan(&[boss]).await.usd, 8.0);
}

#[tokio::test]
async fn test_05_unsafe_links_world_readable_malformed_cache_and_oversized_jsonl_fail_soft() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let boss = make_owner(&paths, "boss");
    let link = make_owner(&paths, "linked");
    let cache = tmp.path().join("index.json");
    let target = tmp.path().join("untouched");

    fs::write(
        boss.session_file.as_deref().unwrap(),
        lines(&[
            header(1, None),
            assistant("own", 4.0),
            json!({ "type": "message", "value": "x".repeat(3 << 20) }),
            warm("last", 1.0),
        ]),
    )
    .unwrap();
    fs::write(&target, "unchanged").unwrap();
    symlink(&target, &cache).unwrap();
    symlink(&target, link.session_file.as_deref().unwrap()).unwrap();
    let meta_path = write_manifest(&paths, &boss, "run_symlink_meta.json", &meta(1, 999.0, None));
    fs::remove_file(&meta_path).unwrap();
    symlink(&target, &meta_path).unwrap();

    let mut a = SpendIndex::with_options(paths.clone(), &cache, 0, Box::new(|| {}));
    assert_eq!(
        totals(&a.scan(&[boss.clone(), link.clone()]).await),
        Totals {
            usd: 5.0,
            missing: 3,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), "unchanged");
    assert_eq!(fs::metadata(&cache).unwrap().mode() & 0o777, 0o600);

    fs::set_permissions(&cache, fs::Permissions::from_mode(0o644)).unwrap();
    let mut b = SpendIndex::with_options(paths.clone(), &cache, 0, Box::new(|| {}));
    assert_eq!(b.scan(&[boss.clone(), link.clone()]).await.usd, 5.0);
    assert!(b.bytes_read > (3 << 20));
    assert_eq!(fs::metadata(&cache).unwrap().mode() & 0o777, 0o600);

    let mut malformed: Value =
        serde_json::from_str(&fs::read_to_string(&cache).unwrap()).unwrap();
    malformed["files"][0][1]["rows"][0][2] = Value::String("NaN".to_string());
    fs::write(&cache, serde_json::to_string(&malformed).unwrap()).unwrap();

    let mut c = SpendIndex::with_options(paths.clone(), &cache, 0, Box::new(|| {}));
    assert_eq!(c.scan(&[boss.clone(), link]).await.usd, 5.0);
    assert!(c.bytes_read > (3 << 20));

    let beyond_cap = make_owner(&paths, "beyond-cap");
    let bc_path = beyond_cap.session_file.as_deref().unwrap();
    fs::write(bc_path, lines(&[header(2, None), assistant("ignored", 999.0)])).unwrap();
    let f = OpenOptions::new().write(true).open(bc_path).unwrap();
    f.set_len(513 << 20).unwrap(); // sparse 513 MiB; must not be read
    drop(f);

    assert_eq!(
        totals(&c.scan(&[boss, beyond_cap]).await),
        Totals {
            usd: 5.0,
            missing: 3,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );
    assert_eq!(c.bytes_read, 0);
}

#[tokio::test]
async fn test_06_mid_scan_rotation_cannot_publish_rows_from_replaced_inode() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let boss = make_owner(&paths, "boss");
    let file = boss.session_file.clone().unwrap();

    fs::write(&file, lines(&[header(1, None), compact("old-inode", 1.0)])).unwrap();
    let padding = lines(&[json!({
        "type": "message",
        "message": { "role": "toolResult", "content": "x".repeat(1 << 20) }
    })]);
    for _ in 0..10 {
        append_str(&file, &padding);
    }

    let rotate = Arc::new(AtomicBool::new(true));
    let rotate_c = Arc::clone(&rotate);
    let file_c = file.clone();
    let mut idx = SpendIndex::with_options(
        paths,
        tmp.path().join("idx.json"),
        0,
        Box::new(move || {
            if rotate_c.swap(false, Ordering::SeqCst) {
                let new_path = format!("{file_c}.new");
                fs::write(&new_path, lines(&[header(1, None), compact("new-inode", 2.0)])).unwrap();
                fs::rename(&new_path, &file_c).unwrap();
            }
        }),
    );

    assert_eq!(
        totals(&idx.scan(std::slice::from_ref(&boss)).await),
        Totals {
            usd: 0.0,
            missing: 1,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );
    assert_eq!(idx.scan(&[boss]).await.usd, 2.0);
}

#[tokio::test]
async fn test_07_stale_same_inode_fallback_is_distinct_from_unfinished_tail() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let boss = make_owner(&paths, "boss");
    let path = boss.session_file.clone().unwrap();

    fs::write(&path, lines(&[header(1, None), assistant("safe", 6.0)])).unwrap();

    let grow = Arc::new(AtomicBool::new(false));
    let grow_c = Arc::clone(&grow);
    let path_c = path.clone();
    let mut idx = SpendIndex::with_options(
        paths,
        tmp.path().join("idx.json"),
        0,
        Box::new(move || {
            if grow_c.swap(false, Ordering::SeqCst) {
                append_str(&path_c, &lines(&[warm("late", 1.0)]));
            }
        }),
    );

    assert_eq!(idx.scan(std::slice::from_ref(&boss)).await.usd, 6.0);
    let pad = lines(&[json!({
        "type": "message",
        "message": { "role": "toolResult", "content": "x".repeat(1 << 20) }
    })]);
    for _ in 0..10 {
        append_str(&path, &pad);
    }
    grow.store(true, Ordering::SeqCst);

    let stale = idx.scan(std::slice::from_ref(&boss)).await;
    assert_eq!(stale.usd, 6.0);
    assert_eq!(stale.stale_inputs, 1);
    assert_eq!(stale.pending, 0);
    assert!(stale.missing > 0);

    assert_eq!(
        totals(&idx.scan(&[boss]).await),
        Totals {
            usd: 7.0,
            missing: 0,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );
}

#[tokio::test]
async fn test_08_nested_installed_forks_run_layout_contributes_8_75_before_after_adoption() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let boss = make_owner(&paths, "boss");
    let inherited = assistant("base", 6.0);

    fs::write(
        boss.session_file.as_deref().unwrap(),
        lines(&[header(1, None), inherited.clone()]),
    )
    .unwrap();
    let session_file = nested(
        &boss,
        "forks/run/2026-01-01T00-00-00-000Z_11111111-1111-1111-1111-111111111112.jsonl",
    );
    fs::write(
        &session_file,
        lines(&[
            header(2, boss.session_file.as_deref()),
            inherited,
            assistant("child", 2.0),
            compact("child-compact", 0.75),
        ]),
    )
    .unwrap();

    let mut m = meta(1, 2.0, None);
    m["agent"] = Value::String("helper".to_string());
    write_manifest(&paths, &boss, "run_helper_meta.json", &m);

    let not_a_slot = nested(&boss, "run/not-a-slot/other.jsonl");
    fs::write(&not_a_slot, lines(&[header(5, None), assistant("foreign", 999.0)])).unwrap();

    let mut idx = SpendIndex::with_options(paths, tmp.path().join("idx.json"), 0, Box::new(|| {}));
    let adopted = SpendOwner {
        name: "adopted-fork".to_string(),
        session_file: Some(session_file.to_string_lossy().into_owned()),
        node: None,
        offline: None,
        source_path: None,
    };
    for roster in [vec![boss.clone()], vec![boss, adopted]] {
        assert_eq!(
            totals(&idx.scan(&roster).await),
            Totals {
                usd: 8.75,
                missing: 0,
                pending: 0,
                mirrors: 0,
                offline: 0
            }
        );
    }
}

#[tokio::test]
async fn test_09_adopted_fresh_run0_plus_legacy_manifest_and_header_only_fallback() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let boss = make_owner(&paths, "boss");
    fs::write(
        boss.session_file.as_deref().unwrap(),
        lines(&[header(1, None), assistant("base", 6.0)]),
    )
    .unwrap();

    let session_file = nested(&boss, "run/run-0/session.jsonl");
    let child = SpendOwner {
        name: "adopted-fresh".to_string(),
        session_file: Some(session_file.to_string_lossy().into_owned()),
        node: None,
        offline: None,
        source_path: None,
    };
    let mut m = meta(1, 2.0, None);
    m["agent"] = Value::String("helper".to_string());
    let mpath = write_manifest(&paths, &boss, "run_helper_meta.json", &m);

    fs::write(&session_file, lines(&[header(2, None), assistant("child", 2.0)])).unwrap();
    let mut idx = SpendIndex::with_options(paths, tmp.path().join("idx.json"), 0, Box::new(|| {}));
    assert_eq!(
        totals(&idx.scan(&[boss.clone(), child.clone()]).await),
        Totals {
            usd: 8.0,
            missing: 0,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );

    fs::write(&session_file, lines(&[header(2, None)])).unwrap();
    assert_eq!(
        totals(&idx.scan(&[boss.clone(), child.clone()]).await),
        Totals {
            usd: 8.0,
            missing: 1,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );

    let mut m_explicit = meta(1, 2.0, Some(2));
    m_explicit["agent"] = Value::String("helper".to_string());
    fs::write(&mpath, serde_json::to_string(&m_explicit).unwrap()).unwrap();
    assert_eq!(
        totals(&idx.scan(&[boss.clone(), child.clone()]).await),
        Totals {
            usd: 8.0,
            missing: 1,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );

    fs::write(
        &session_file,
        format!(
            "{}{}",
            lines(&[header(2, None), assistant("partial-child", 1.0)]),
            "{\"type\":"
        ),
    )
    .unwrap();
    assert_eq!(
        totals(&idx.scan(&[boss.clone(), child.clone()]).await),
        Totals {
            usd: 7.0,
            missing: 1,
            pending: 1,
            mirrors: 0,
            offline: 0
        }
    );

    let mut m_conflict = meta(1, 400.0, Some(9));
    m_conflict["agent"] = Value::String("helper".to_string());
    fs::write(&mpath, serde_json::to_string(&m_conflict).unwrap()).unwrap();
    assert_eq!(
        totals(&idx.scan(&[boss, child]).await),
        Totals {
            usd: 7.0,
            missing: 1,
            pending: 1,
            mirrors: 0,
            offline: 0
        }
    );
}

#[tokio::test]
async fn test_10_moved_fresh_native_adoption_suppresses_unbound_legacy_manifest() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let boss = make_owner(&paths, "boss");
    let external = tmp.path().join("standalone");
    fs::create_dir_all(&external).unwrap();
    let session_file = external.join("renamed.jsonl");

    fs::write(
        boss.session_file.as_deref().unwrap(),
        lines(&[header(1, None), assistant("parent", 6.0)]),
    )
    .unwrap();
    let original = nested(&boss, "run/run-0/session.jsonl");
    fs::write(&original, lines(&[header(2, None), assistant("child", 2.0)])).unwrap();
    let mut m = meta(1, 2.0, None);
    m["agent"] = Value::String("helper".to_string());
    let artifact = write_manifest(&paths, &boss, "run_helper_meta.json", &m);
    fs::rename(&original, &session_file).unwrap();

    let roster = vec![
        boss,
        SpendOwner {
            name: "moved".to_string(),
            session_file: Some(session_file.to_string_lossy().into_owned()),
            node: None,
            offline: None,
            source_path: None,
        },
    ];
    let mut idx = SpendIndex::with_options(paths, tmp.path().join("idx.json"), 0, Box::new(|| {}));
    let result = idx.scan(&roster).await;
    assert_eq!(
        totals(&result),
        Totals {
            usd: 8.0,
            missing: 1,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );

    let result_c = result.clone();
    let service = SpendService::with_default_timeout(
        move |_agents, reply| {
            reply(SpendReply::Result(Some(result_c.clone())));
            Box::new(|| {})
        },
        || {},
    );
    service.refresh(roster.clone());
    assert_eq!(service.snapshot(&roster).index, SpendIndexStatus::Partial);

    let mut m_path = meta(1, 2.0, None);
    m_path["agent"] = Value::String("helper".to_string());
    m_path["sessionFile"] = Value::String(original.to_string_lossy().into_owned());
    fs::write(&artifact, serde_json::to_string(&m_path).unwrap()).unwrap();
    assert_eq!(
        totals(&idx.scan(&roster).await),
        Totals {
            usd: 8.0,
            missing: 1,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );

    let mut m_known = meta(1, 2.0, Some(2));
    m_known["agent"] = Value::String("helper".to_string());
    m_known["sessionFile"] = Value::String(original.to_string_lossy().into_owned());
    fs::write(&artifact, serde_json::to_string(&m_known).unwrap()).unwrap();
    assert_eq!(
        totals(&idx.scan(&roster).await),
        Totals {
            usd: 8.0,
            missing: 0,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );
}

#[tokio::test]
async fn test_11_custom_path_child_and_unrelated_adoption_not_matched_by_price() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let boss = make_owner(&paths, "boss");
    let custom = tmp.path().join("custom/run/run-0");
    fs::create_dir_all(&custom).unwrap();
    let session_file = custom.join("session.jsonl");

    fs::write(
        boss.session_file.as_deref().unwrap(),
        lines(&[header(1, None), assistant("boss", 6.0)]),
    )
    .unwrap();
    fs::write(&session_file, lines(&[header(2, None), assistant("fresh", 2.0)])).unwrap();
    fs::write(
        custom.join("neighbor.jsonl"),
        lines(&[header(3, None), assistant("neighbor", 999.0)]),
    )
    .unwrap();
    let mut m = meta(1, 2.0, None);
    m["agent"] = Value::String("helper".to_string());
    let artifact = write_manifest(&paths, &boss, "run_helper_meta.json", &m);

    let all = vec![
        boss,
        SpendOwner {
            name: "external".to_string(),
            session_file: Some(session_file.to_string_lossy().into_owned()),
            node: None,
            offline: None,
            source_path: None,
        },
    ];
    let mut idx = SpendIndex::with_options(paths, tmp.path().join("idx.json"), 0, Box::new(|| {}));
    assert_eq!(
        totals(&idx.scan(&all).await),
        Totals {
            usd: 8.0,
            missing: 1,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );

    fs::write(&session_file, lines(&[header(4, None), assistant("unrelated", 2.0)])).unwrap();
    assert_eq!(
        totals(&idx.scan(&all).await),
        Totals {
            usd: 8.0,
            missing: 1,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );

    let mut m_explicit = meta(1, 2.0, Some(2));
    m_explicit["agent"] = Value::String("helper".to_string());
    fs::write(&artifact, serde_json::to_string(&m_explicit).unwrap()).unwrap();
    assert_eq!(
        totals(&idx.scan(&all).await),
        Totals {
            usd: 10.0,
            missing: 0,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );
}

#[tokio::test]
async fn test_12_adopting_external_root_does_not_scan_child_and_manifest_beside_it() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let external = tmp.path().join("external");
    let session_file = external.join("parent.jsonl");
    let adopted = SpendOwner {
        name: "adopted-parent".to_string(),
        session_file: Some(session_file.to_string_lossy().into_owned()),
        node: None,
        offline: None,
        source_path: None,
    };
    let child = nested(&adopted, "run/run-0/session.jsonl");
    fs::write(&session_file, lines(&[header(1, None), assistant("parent", 6.0)])).unwrap();
    fs::write(
        &child,
        lines(&[header(2, None), assistant("child", 2.0), compact("saved", 0.75)]),
    )
    .unwrap();
    fs::create_dir_all(external.join("subagent-artifacts")).unwrap();
    let mut m = meta(1, 2.0, None);
    m["agent"] = Value::String("helper".to_string());
    fs::write(
        external.join("subagent-artifacts/run_helper_meta.json"),
        serde_json::to_string(&m).unwrap(),
    )
    .unwrap();

    let mut idx = SpendIndex::with_options(paths, tmp.path().join("idx.json"), 0, Box::new(|| {}));
    assert_eq!(
        totals(&idx.scan(&[adopted]).await),
        Totals {
            usd: 6.0,
            missing: 0,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );
    assert_eq!(idx.bytes_read, fs::metadata(&session_file).unwrap().len());
}

#[tokio::test]
async fn test_13_unindexed_and_explicit_zero_aliases_without_native_log() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let boss = make_owner(&paths, "boss");
    fs::write(
        boss.session_file.as_deref().unwrap(),
        lines(&[header(1, None), assistant("parent", 6.0)]),
    )
    .unwrap();
    let all = vec![boss.clone()];
    let mut idx = SpendIndex::with_options(
        paths.clone(),
        tmp.path().join("idx.json"),
        0,
        Box::new(|| {}),
    );

    let mut m1 = meta(1, 2.0, None);
    m1["agent"] = Value::String("helper".to_string());
    m1["timestamp"] = json!(1);
    write_manifest(&paths, &boss, "run_helper_meta.json", &m1);
    let other = write_manifest(&paths, &boss, "run_helper_0_meta.json", &m1);
    assert_eq!(
        totals(&idx.scan(&all).await),
        Totals {
            usd: 8.0,
            missing: 0,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );

    m1["timestamp"] = json!(2);
    fs::write(&other, serde_json::to_string(&m1).unwrap()).unwrap();
    assert_eq!(
        totals(&idx.scan(&all).await),
        Totals {
            usd: 8.0,
            missing: 1,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );

    let mut m99 = meta(1, 99.0, None);
    m99["agent"] = Value::String("helper".to_string());
    m99["timestamp"] = json!(2);
    fs::write(&other, serde_json::to_string(&m99).unwrap()).unwrap();
    assert_eq!(
        totals(&idx.scan(&all).await),
        Totals {
            usd: 8.0,
            missing: 1,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );

    let mut m_c3 = meta(1, 2.0, Some(3));
    m_c3["agent"] = Value::String("helper".to_string());
    m_c3["timestamp"] = json!(1);
    fs::write(&other, serde_json::to_string(&m_c3).unwrap()).unwrap();
    let mut m_c2 = meta(1, 2.0, Some(2));
    m_c2["agent"] = Value::String("helper".to_string());
    m_c2["timestamp"] = json!(1);
    write_manifest(&paths, &boss, "run_helper_meta.json", &m_c2);
    assert_eq!(
        totals(&idx.scan(&all).await),
        Totals {
            usd: 6.0,
            missing: 1,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );

    // Agent whose real name ends in `_0` vs slot 0 of `helper`
    let mut mh = meta(1, 2.0, None);
    mh["agent"] = Value::String("helper".to_string());
    write_manifest(&paths, &boss, "run_helper_meta.json", &mh);
    let mut mh0 = meta(1, 3.0, None);
    mh0["agent"] = Value::String("helper_0".to_string());
    fs::write(&other, serde_json::to_string(&mh0).unwrap()).unwrap();
    let mut mh1 = meta(1, 4.0, None);
    mh1["agent"] = Value::String("helper".to_string());
    write_manifest(&paths, &boss, "run_helper_1_meta.json", &mh1);
    assert_eq!(
        totals(&idx.scan(&all).await),
        Totals {
            usd: 15.0,
            missing: 0,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );

    fs::write(&other, serde_json::to_string(&meta(1, 3.0, None)).unwrap()).unwrap();
    assert_eq!(
        totals(&idx.scan(&all).await),
        Totals {
            usd: 12.0,
            missing: 1,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );
}

#[tokio::test]
async fn test_14_fresh_fanout_slots_do_not_consume_another_slot_or_unrelated_run() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let boss = make_owner(&paths, "boss");
    fs::write(
        boss.session_file.as_deref().unwrap(),
        lines(&[header(1, None), assistant("parent", 6.0)]),
    )
    .unwrap();

    let child_a = nested(&boss, "run/run-0/session.jsonl");
    let child_b = nested(&boss, "run/run-1/session.jsonl");
    fs::write(&child_a, lines(&[header(2, None), assistant("first", 2.0)])).unwrap();
    fs::write(&child_b, lines(&[header(3, None), assistant("second", 3.0)])).unwrap();

    let mut m0 = meta(1, 2.0, None);
    m0["agent"] = Value::String("helper".to_string());
    write_manifest(&paths, &boss, "run_helper_0_meta.json", &m0);
    let mut m1 = meta(1, 3.0, None);
    m1["agent"] = Value::String("helper".to_string());
    write_manifest(&paths, &boss, "run_helper_1_meta.json", &m1);
    let mut md = meta(1, 1.0, None);
    md["runId"] = Value::String("different".to_string());
    md["agent"] = Value::String("helper".to_string());
    write_manifest(&paths, &boss, "different_helper_meta.json", &md);

    let mut idx =
        SpendIndex::with_options(paths.clone(), tmp.path().join("idx.json"), 0, Box::new(|| {}));
    assert_eq!(
        totals(&idx.scan(std::slice::from_ref(&boss)).await),
        Totals {
            usd: 12.0,
            missing: 0,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );

    let mut m3 = meta(1, 99.0, None);
    m3["agent"] = Value::String("helper".to_string());
    write_manifest(&paths, &boss, "run_helper_3_meta.json", &m3);
    assert_eq!(
        totals(&idx.scan(&[boss]).await),
        Totals {
            usd: 12.0,
            missing: 1,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );
}

#[tokio::test]
async fn test_15_sibling_copies_remain_one_6_dollar_call_after_parent_rewrite_and_cached_restart() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let boss = make_owner(&paths, "boss");
    let a = make_owner(&paths, "sibling-a");
    let b = make_owner(&paths, "sibling-b");

    let copy = assistant("gone-from-parent", 6.0);
    let remain = assistant("remain", 1.0);
    fs::write(
        boss.session_file.as_deref().unwrap(),
        lines(&[header(1, None), copy.clone(), remain.clone()]),
    )
    .unwrap();
    fs::write(
        a.session_file.as_deref().unwrap(),
        lines(&[
            header(2, boss.session_file.as_deref()),
            copy.clone(),
            remain.clone(),
            assistant("one", 2.0),
        ]),
    )
    .unwrap();
    fs::write(
        b.session_file.as_deref().unwrap(),
        lines(&[
            header(3, boss.session_file.as_deref()),
            copy,
            remain.clone(),
            assistant("two", 3.0),
        ]),
    )
    .unwrap();

    let cache = tmp.path().join("idx.json");
    let all = vec![boss.clone(), a.clone(), b.clone()];
    let mut idx = SpendIndex::with_options(paths.clone(), &cache, 0, Box::new(|| {}));
    assert_eq!(
        totals(&idx.scan(&all).await),
        Totals {
            usd: 12.0,
            missing: 0,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );

    fs::write(
        boss.session_file.as_deref().unwrap(),
        lines(&[header(1, None), remain.clone()]),
    )
    .unwrap();
    let mut idx = SpendIndex::with_options(paths, &cache, 0, Box::new(|| {}));
    assert_eq!(
        totals(&idx.scan(&all).await),
        Totals {
            usd: 12.0,
            missing: 0,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );
    assert_eq!(idx.scan(&all).await.usd, 12.0);
    assert_eq!(idx.bytes_read, 0);

    let mut summary = compact("same-id", 2.0);
    summary["type"] = Value::String("branch_summary".to_string());
    append_str(
        boss.session_file.as_deref().unwrap(),
        &lines(&[compact("same-id", 1.0), assistant("no-date", 1.0)]),
    );
    let mut no_date_99 = assistant("no-date", 99.0);
    no_date_99.as_object_mut().unwrap().remove("timestamp");
    append_str(a.session_file.as_deref().unwrap(), &lines(&[summary, no_date_99]));
    fs::write(
        b.session_file.as_deref().unwrap(),
        lines(&[
            header(3, boss.session_file.as_deref()),
            assistant("gone-from-parent", 7.0),
            remain,
            assistant("two", 3.0),
        ]),
    )
    .unwrap();

    assert_eq!(
        totals(&idx.scan(&all).await),
        Totals {
            usd: 16.0,
            missing: 3,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );
}

#[tokio::test]
async fn test_16_disjoint_duplicate_mirrors_not_unioned_symlinked_child_stems_stay_out() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let a = make_owner_ext(&paths, "copy-a", Some("laptop"), None, None);
    let b = make_owner_ext(&paths, "copy-b", Some("other"), None, None);

    fs::write(
        a.session_file.as_deref().unwrap(),
        lines(&[header(1, None), assistant("current", 4.0)]),
    )
    .unwrap();
    fs::write(
        b.session_file.as_deref().unwrap(),
        lines(&[header(1, None), assistant("removed", 999.0)]),
    )
    .unwrap();

    let outside = tmp.path().join("foreign");
    let stem = a
        .session_file
        .as_deref()
        .unwrap()
        .strip_suffix(".jsonl")
        .unwrap();
    fs::create_dir_all(outside.join("run/run-0")).unwrap();
    fs::write(
        outside.join("run/run-0/session.jsonl"),
        lines(&[header(7, None), assistant("should-not-read", 500.0)]),
    )
    .unwrap();
    symlink(&outside, stem).unwrap();

    let mut idx = SpendIndex::with_options(paths, tmp.path().join("idx.json"), 0, Box::new(|| {}));
    assert_eq!(
        totals(&idx.scan(&[b, a]).await),
        Totals {
            usd: 4.0,
            missing: 2,
            pending: 0,
            mirrors: 2,
            offline: 0
        }
    );
}

#[test]
fn test_17_native_charges_lineage_depth_32_and_cycle_handling() {
    // Chain of 33 ancestors exceeds depth 32 -> unresolved lineage increments missing.
    let mut sessions = Vec::new();
    for i in 0..=33 {
        let id = format!("s{i}");
        let parent = if i == 0 { None } else { Some(format!("s{}", i - 1)) };
        sessions.push((
            id,
            NativeSession {
                path: format!("/p/{i}.jsonl"),
                local: true,
                stale: false,
                parent,
                rows: vec![Charge(
                    format!("r{i}"),
                    DATE.to_string(),
                    1.0,
                    ChargeKind::Assistant,
                )]
                .into(),
            },
        ));
    }
    let res = native_charges(&sessions);
    // s0..s32 resolve (depth 0..32 -> 33 sessions * $1 = $33); s33 has depth 33 -> unresolved (+1 missing).
    assert_eq!(res.usd, 33.0);
    assert_eq!(res.missing, 1);

    // Cycle A <-> B -> both unresolved (+2 missing, $0).
    let cycle = vec![
        (
            "a".to_string(),
            NativeSession {
                path: "/p/a.jsonl".to_string(),
                local: true,
                stale: false,
                parent: Some("b".to_string()),
                rows: vec![Charge("x".to_string(), DATE.to_string(), 5.0, ChargeKind::CacheWarm)].into(),
            },
        ),
        (
            "b".to_string(),
            NativeSession {
                path: "/p/b.jsonl".to_string(),
                local: true,
                stale: false,
                parent: Some("a".to_string()),
                rows: vec![Charge("y".to_string(), DATE.to_string(), 5.0, ChargeKind::BranchSummary)].into(),
            },
        ),
    ];
    let cyc_res = native_charges(&cycle);
    assert_eq!(cyc_res.usd, 0.0);
    assert_eq!(cyc_res.missing, 2);
}

#[tokio::test]
async fn test_18_all_four_charge_kinds_and_direct_cache_warm_type() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let boss = make_owner(&paths, "boss");
    let direct_warm = json!({
        "id": "cw-direct",
        "timestamp": DATE,
        "type": "cache_warm",
        "usage": { "cost": { "total": 0.125 } }
    });
    let branch_sum = json!({
        "id": "bs-1",
        "timestamp": DATE,
        "type": "branch_summary",
        "usage": { "cost": { "total": 0.375 } }
    });
    fs::write(
        boss.session_file.as_deref().unwrap(),
        lines(&[
            header(1, None),
            assistant("a1", 2.0),
            compact("c1", 0.5),
            warm("cw-usage", 0.25),
            direct_warm,
            branch_sum,
        ]),
    )
    .unwrap();

    let mut idx = SpendIndex::with_options(paths, tmp.path().join("idx.json"), 0, Box::new(|| {}));
    assert_eq!(
        totals(&idx.scan(&[boss]).await),
        Totals {
            usd: 3.25,
            missing: 0,
            pending: 0,
            mirrors: 0,
            offline: 0
        }
    );
}

#[tokio::test]
async fn test_19_world_readable_cache_dir_refuses_cache_write_and_load() {
    let tmp = TempDir::new().unwrap();
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755)).unwrap();
    let paths = Paths::new(tmp.path());
    let boss = make_owner(&paths, "boss");
    fs::write(
        boss.session_file.as_deref().unwrap(),
        lines(&[header(1, None), assistant("a1", 2.0)]),
    )
    .unwrap();
    let cache = tmp.path().join("idx.json");
    let mut idx = SpendIndex::with_options(paths, &cache, 0, Box::new(|| {}));
    assert_eq!(idx.scan(&[boss]).await.usd, 2.0);
    assert!(!cache.exists(), "must not write cache in non-0700 directory");
}

#[tokio::test]
async fn test_20_hardlinked_cache_refused_and_nested_child_depth_4_cap() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let boss = make_owner(&paths, "boss");
    fs::write(
        boss.session_file.as_deref().unwrap(),
        lines(&[header(1, None), assistant("a1", 3.0)]),
    )
    .unwrap();
    let cache = tmp.path().join("idx.json");
    let mut idx1 = SpendIndex::with_options(paths.clone(), &cache, 0, Box::new(|| {}));
    assert_eq!(idx1.scan(std::slice::from_ref(&boss)).await.usd, 3.0);
    assert!(cache.exists());

    // Hardlink the cache file (nlink == 2) -> must be ignored and rebuilt from source.
    let hard = tmp.path().join("hardlink.json");
    fs::hard_link(&cache, &hard).unwrap();
    let mut idx2 = SpendIndex::with_options(paths.clone(), &cache, 0, Box::new(|| {}));
    assert_eq!(idx2.scan(std::slice::from_ref(&boss)).await.usd, 3.0);
    assert!(idx2.bytes_read > 0, "hardlinked cache must not be trusted");
    // Atomic rename replaced `cache` with a fresh nlink==1 inode.
    assert_eq!(fs::metadata(&cache).unwrap().nlink(), 1);
    let _ = fs::remove_file(&hard);

    // Build nested children down to depth 4 (depth 0 -> 1 -> 2 -> 3 -> 4):
    // depth 4 stem exists -> rejected with missing++
    let mut parent_file = PathBuf::from(boss.session_file.as_deref().unwrap());
    for d in 1..=4u32 {
        let stem = parent_file
            .to_string_lossy()
            .strip_suffix(".jsonl")
            .unwrap()
            .to_string();
        let child_dir = PathBuf::from(&stem).join(format!("r{d}/run-0"));
        fs::create_dir_all(&child_dir).unwrap();
        let child_file = child_dir.join("session.jsonl");
        fs::write(
            &child_file,
            lines(&[header(d + 10, None), assistant(&format!("c{d}"), 1.0)]),
        )
        .unwrap();
        parent_file = child_file;
    }
    // Create a stem dir under the depth-4 child to trigger the depth >= 4 guard.
    let depth4_stem = parent_file
        .to_string_lossy()
        .strip_suffix(".jsonl")
        .unwrap()
        .to_string();
    fs::create_dir_all(&depth4_stem).unwrap();

    let mut idx3 = SpendIndex::with_options(paths, tmp.path().join("depth.json"), 0, Box::new(|| {}));
    let res = idx3.scan(&[boss]).await;
    // boss ($3) + 4 nested children ($1 each) = $7; depth-4 stem triggers missing = 1
    assert_eq!(res.usd, 7.0);
    assert_eq!(res.missing, 1);
}

/// Rust-only: a worker's spend split into its own sessions and its pi-subagents children, so the
/// card can show "$12.00 (incl. $7.00 subagents)". One parent, two children; child B is resumed
/// twice: in place (more rows appended to its session.jsonl, as pi-subagents does) and as a new
/// session in a second run slot that repeats B's history (parentSession -> B). Nothing is counted
/// twice, across rescans and a cache reload; a second worker's numbers stay its own.
#[tokio::test]
async fn test_21_owner_split_own_vs_subagents_with_resumed_child() {
    let tmp = fixture_dir();
    let paths = Paths::new(tmp.path());
    let w = make_owner(&paths, "w");
    let other = make_owner(&paths, "other");
    let wf = w.session_file.clone().unwrap();
    fs::write(&wf, lines(&[header(1, None), assistant("p1", 4.0), compact("p2", 1.0)])).unwrap();
    fs::write(other.session_file.as_deref().unwrap(), lines(&[header(4, None), assistant("o1", 0.25)])).unwrap();
    let a = nested(&w, "runA/run-0/session.jsonl");
    let b = nested(&w, "runB/run-0/session.jsonl");
    fs::write(&a, lines(&[header(2, None), assistant("a1", 2.0)])).unwrap();
    fs::write(&b, lines(&[header(3, None), assistant("b1", 1.0), assistant("b2", 2.0)])).unwrap();
    let roster = [w.clone(), other.clone()];
    let cache = tmp.path().join("idx.json");

    let split = |r: &IndexedSpend, n: &str| r.owners.get(n).map(|o| (o.own, o.subagents));
    let mut idx = SpendIndex::with_options(paths.clone(), cache.clone(), 0, Box::new(|| {}));
    let r1 = idx.scan(&roster).await;
    assert_eq!((r1.usd, r1.missing), (10.25, 0));
    assert_eq!(split(&r1, "w"), Some((5.0, 5.0)));
    assert_eq!(split(&r1, "other"), Some((0.25, 0.0)));

    // Resumed in place: B's file grows.
    append_str(b.to_str().unwrap(), &lines(&[assistant("b3", 1.5)]));
    // Resumed as a new session in run-1 that repeats B's rows and adds one.
    let b2 = nested(&w, "runB/run-1/session.jsonl");
    fs::write(
        &b2,
        lines(&[header(5, Some(b.to_str().unwrap())), assistant("b1", 1.0), assistant("b2", 2.0), assistant("b3", 1.5), assistant("b4", 0.5)]),
    )
    .unwrap();
    let r2 = idx.scan(&roster).await;
    assert_eq!((r2.usd, r2.missing), (12.25, 0), "B's repeated history counted once");
    assert_eq!(split(&r2, "w"), Some((5.0, 7.0)));
    assert_eq!(split(&r2, "other"), Some((0.25, 0.0)));

    // Unchanged rescan and a fresh index from the cache: the same split.
    let r3 = idx.scan(&roster).await;
    assert_eq!((r3.usd, split(&r3, "w")), (12.25, Some((5.0, 7.0))));
    let mut fresh = SpendIndex::with_options(paths.clone(), cache, 0, Box::new(|| {}));
    let r4 = fresh.scan(&roster).await;
    assert_eq!((r4.usd, split(&r4, "w")), (12.25, Some((5.0, 7.0))));
    let sum: f64 = r4.owners.values().map(|o| o.own + o.subagents).sum();
    assert_eq!(sum, r4.usd, "the split adds up to the total");
}
