//! Pins the peak RSS of a spend scan over a large home (boss: the spend scan must stream the
//! session files, not hold them). Fixture: 16 agents x 8 MiB pi sessions (128 MiB) with the row
//! mix of real sessions: big tool results, long assistant texts, a usage row per assistant turn.
//! The scan runs in a fresh child process (this test binary re-executed), so the number is the
//! scan's own high-water mark (VmHWM), not the test harness's.

use perch_core::paths::Paths;
use perch_spend::{SpendIndex, SpendOwner};
use std::fmt::Write as _;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const AGENTS: usize = 16;
const FILE_BYTES: usize = 8 << 20;
/// Peak RSS limit for a cold scan plus a warm rescan of the 128 MiB fixture, in KiB.
const LIMIT_KIB: u64 = 36 * 1024; // before the fix: 55 MB; after: 27 MB

fn vm_hwm_kib() -> u64 {
    let s = fs::read_to_string("/proc/self/status").unwrap();
    s.lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        .unwrap()
}

fn owners(home: &Path) -> Vec<SpendOwner> {
    let paths = Paths::new(home.to_path_buf());
    (0..AGENTS)
        .map(|i| {
            let name = format!("w{i}");
            SpendOwner {
                name: name.clone(),
                session_file: Some(paths.session_dir(&name).join("s.jsonl").to_string_lossy().into_owned()),
                node: None,
                offline: None,
                source_path: None,
            }
        })
        .collect()
}

fn write_fixture(home: &Path) {
    // Denser than a real session (a 108 MB boss session has 8k priced rows; here ~29k in
    // 128 MiB), so the dedupe's per-row cost dominates the peak.
    let filler = "lorem ipsum dolor sit amet, \\\"quoted\\\" text and code {x: 1}\\n".repeat(400); // ~24 KB
    for (i, o) in owners(home).iter().enumerate() {
        let f = Path::new(o.session_file.as_deref().unwrap());
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        let mut out = String::with_capacity(FILE_BYTES + 200_000);
        let _ = writeln!(out, r#"{{"type":"session","version":3,"id":"aaaaaaaa-0000-4000-8000-{i:012}","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp"}}"#);
        let mut n = 0usize;
        while out.len() < FILE_BYTES {
            n += 1;
            let ts = "2026-01-01T00:00:00.000Z";
            let cut = |k: usize, max: usize| {
                let mut e = (n * k) % max;
                while filler.as_bytes().get(e.wrapping_sub(1)) == Some(&b'\\') {
                    e -= 1;
                }
                &filler[..e]
            };
            let _ = writeln!(out, r#"{{"type":"message","id":"a{n:07}","timestamp":"{ts}","message":{{"role":"assistant","content":[{{"type":"text","text":"{}"}},{{"type":"toolCall","id":"c{n}","name":"bash","arguments":{{"command":"ls"}}}}],"usage":{{"input":1200,"output":300,"cacheRead":50000,"cost":{{"total":0.0123}}}}}}}}"#, cut(7919, 3000));
            let _ = writeln!(out, r#"{{"type":"message","id":"t{n:07}","timestamp":"{ts}","message":{{"role":"toolResult","toolCallId":"c{n}","content":[{{"type":"text","text":"{}"}}]}}}}"#, cut(104729, 5000));
            if n.is_multiple_of(4) {
                let _ = writeln!(out, r#"{{"type":"message","id":"u{n:07}","timestamp":"{ts}","message":{{"role":"user","content":[{{"type":"text","text":"{}"}}]}}}}"#, cut(31, 800));
            }
        }
        fs::write(f, out).unwrap();
    }
}

/// The child: cold scan, then a warm rescan after one file grew, then print VmHWM.
#[test]
#[ignore = "child of spend_scan_peak_rss_is_bounded"]
fn peak_rss_child() {
    let Some(home) = std::env::var_os("PERCH_SPEND_RSS_HOME") else { return };
    let home = Path::new(&home);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let before = vm_hwm_kib();
    let os = owners(home);
    let mut idx = SpendIndex::with_options(Paths::new(home.to_path_buf()), home.join("spend-index.json"), 0, Box::new(|| {}));
    let cold = rt.block_on(idx.scan(&os));
    let grow = os[3].session_file.clone().unwrap();
    let mut f = fs::OpenOptions::new().append(true).open(&grow).unwrap();
    writeln!(f, r#"{{"type":"message","id":"zz","timestamp":"2026-01-01T00:00:00.000Z","message":{{"role":"assistant","content":[],"usage":{{"cost":{{"total":1}}}}}}}}"#).unwrap();
    drop(f);
    let warm = rt.block_on(idx.scan(&os));
    println!("RSS before={before} after={} cold_usd={:.4} warm_usd={:.4}", vm_hwm_kib(), cold.usd, warm.usd);
}

#[test]
fn spend_scan_peak_rss_is_bounded() {
    let dir = tempfile::Builder::new().prefix("perch-spend-rss-").tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    write_fixture(dir.path());
    let total: u64 = owners(dir.path())
        .iter()
        .map(|o| fs::metadata(o.session_file.as_deref().unwrap()).unwrap().len())
        .sum();
    assert!(total >= 128 << 20, "fixture is {total} bytes");
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["peak_rss_child", "--exact", "--include-ignored", "--nocapture", "--test-threads=1"])
        .env("PERCH_SPEND_RSS_HOME", dir.path())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "child failed: {text}{}", String::from_utf8_lossy(&out.stderr));
    let line = text
        .lines()
        .find_map(|l| l.find("RSS ").map(|i| &l[i..]))
        .unwrap_or_else(|| panic!("child printed no RSS line: {text}"));
    eprintln!("{line} (fixture {} MiB)", total >> 20);
    let field = |k: &str| -> f64 {
        line.split_whitespace().find_map(|w| w.strip_prefix(k)).unwrap().parse().unwrap()
    };
    // Every assistant row is priced: the scan saw the whole fixture.
    let turns = field("cold_usd=") / 0.0123;
    assert!(turns > 25_000.0, "cold scan priced {turns} turns");
    assert!((field("warm_usd=") - field("cold_usd=") - 1.0).abs() < 1e-6, "warm rescan picked up the append");
    let after = field("after=") as u64;
    assert!(after <= LIMIT_KIB, "peak RSS {after} KiB > {LIMIT_KIB} KiB: the scan holds too much");
}
