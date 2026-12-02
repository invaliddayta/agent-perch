//! The `/api/events` wire format. The snapshot changes about once a second while workers run,
//! and it used to go out whole every time (400 KB with 280 ended workers): 5.8 GB in 36 h on the
//! phone. Now:
//! - the first frame of a connection is the live snapshot (`event: state`); every later frame is
//!   an `event: patch` against the frame before it on the same connection (see [`patch`]);
//! - the live snapshot leaves archived workers out and says how many there are (`archivedCount`);
//!   the page loads them from `GET /api/archive` when the Archive is opened;
//! - the stream is gzipped (one deflate stream per connection, flushed per frame) when the client
//!   takes it.

use axum::body::Bytes;
use flate2::write::GzEncoder;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::Write;

const MAX_LIVE_ENDED: usize = 20;

/// The snapshot as the live stream carries it: all active workers plus the 20 most recently ended
/// non-routine workers (no time window); older/routine ended workers are omitted and counted in
/// `archivedCount`.
pub fn live(snap: &perch_types::Snapshot) -> Value {
    live_value(serde_json::to_value(snap).unwrap_or_else(|_| json!({})))
}

fn live_value(mut v: Value) -> Value {
    let q_workers: std::collections::HashSet<String> = v
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|q| q.get("worker").and_then(Value::as_str).map(String::from))
        .collect();
    let mut n = 0;
    if let Some(ws) = v.get_mut("workers").and_then(Value::as_array_mut) {
        let mut ended: Vec<(usize, f64)> = ws
            .iter()
            .enumerate()
            .filter(|(_, w)| {
                w.get("state").and_then(Value::as_str) == Some("stopped")
                    && w.get("routine").and_then(Value::as_bool) != Some(true)
            })
            .map(|(i, w)| (i, w.get("updated").and_then(Value::as_f64).unwrap_or(0.0)))
            .collect();
        ended.sort_by(|a, b| b.1.total_cmp(&a.1));
        let top_ended: std::collections::HashSet<usize> =
            ended.into_iter().take(MAX_LIVE_ENDED).map(|(i, _)| i).collect();
        let mut idx = 0usize;
        ws.retain(|w| {
            let i = idx;
            idx += 1;
            let stopped = w.get("state").and_then(Value::as_str) == Some("stopped");
            let has_q = w
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| q_workers.contains(name));
            let keep = if stopped {
                top_ended.contains(&i) || has_q
            } else {
                !is_archived(w)
            };
            if !keep {
                n += 1;
            }
            keep
        });
    }
    if let Some(o) = v.as_object_mut() {
        o.insert("archivedCount".into(), n.into());
    }
    v
}

/// `GET /api/archive`: the archived workers the live stream leaves out.
pub fn archive(snap: &perch_types::Snapshot) -> Value {
    archive_value(serde_json::to_value(&snap.workers).unwrap_or_else(|_| json!([])))
}

fn archive_value(v: Value) -> Value {
    Value::Array(v.as_array().into_iter().flatten().filter(|w| is_archived(w)).cloned().collect())
}

fn is_archived(w: &Value) -> bool {
    w.get("archived").and_then(Value::as_bool) == Some(true)
}

/// What turns `old` into `new`, or `None` when they are equal:
/// `{"set": {key: value}, "del": [key], "arr": {key: ops}}` on the top-level keys. An array that
/// mostly kept its items (workers, chat lines, devices) goes as `ops`: `[i, n]` copies `n` items
/// from the old array starting at `i`, `[item]` is a new item.
pub fn patch(old: &Value, new: &Value) -> Option<Value> {
    let (Some(o), Some(n)) = (old.as_object(), new.as_object()) else {
        return Some(json!({ "set": new }));
    };
    let (mut set, mut arr) = (Map::new(), Map::new());
    for (k, nv) in n {
        match (o.get(k), nv) {
            (Some(ov), _) if ov == nv => {}
            (Some(Value::Array(oa)), Value::Array(na)) => match list_ops(oa, na) {
                Some(ops) => {
                    arr.insert(k.clone(), ops);
                }
                None => {
                    set.insert(k.clone(), nv.clone());
                }
            },
            _ => {
                set.insert(k.clone(), nv.clone());
            }
        }
    }
    let del: Vec<&String> = o.keys().filter(|k| !n.contains_key(*k)).collect();
    if set.is_empty() && arr.is_empty() && del.is_empty() {
        return None;
    }
    let mut p = Map::new();
    if !set.is_empty() {
        p.insert("set".into(), Value::Object(set));
    }
    if !arr.is_empty() {
        p.insert("arr".into(), Value::Object(arr));
    }
    if !del.is_empty() {
        p.insert("del".into(), json!(del));
    }
    Some(Value::Object(p))
}

/// Copy runs and new items for `new` from `old`; `None` when nothing could be copied.
fn list_ops(old: &[Value], new: &[Value]) -> Option<Value> {
    let keys: Vec<String> = old.iter().map(Value::to_string).collect();
    let mut first: HashMap<&str, usize> = HashMap::new();
    for (i, k) in keys.iter().enumerate() {
        first.entry(k.as_str()).or_insert(i);
    }
    let mut ops = Vec::new();
    let mut run: Option<(usize, usize)> = None;
    let mut copied = 0;
    for item in new {
        let k = item.to_string();
        if let Some((s, n)) = run {
            if keys.get(s + n).is_some_and(|x| *x == k) {
                run = Some((s, n + 1));
                continue;
            }
            ops.push(json!([s, n]));
            copied += n;
            run = None;
        }
        match first.get(k.as_str()) {
            Some(&i) => run = Some((i, 1)),
            None => ops.push(Value::Array(vec![item.clone()])),
        }
    }
    if let Some((s, n)) = run {
        ops.push(json!([s, n]));
        copied += n;
    }
    (copied > 0).then_some(Value::Array(ops))
}

/// Applies a [`patch`] (the page does the same in perch-ui `json::apply_patch`; tests use this one).
#[cfg(test)]
fn apply(old: &Value, p: &Value) -> Value {
    let mut o = old.as_object().cloned().unwrap_or_default();
    for (k, v) in p.get("set").and_then(Value::as_object).into_iter().flatten() {
        o.insert(k.clone(), v.clone());
    }
    for (k, ops) in p.get("arr").and_then(Value::as_object).into_iter().flatten() {
        let prev = o.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
        let mut out = Vec::new();
        for op in ops.as_array().into_iter().flatten() {
            match op.as_array().map(Vec::as_slice) {
                Some([i, n]) if i.is_u64() && n.is_u64() => {
                    let (i, n) = (i.as_u64().unwrap() as usize, n.as_u64().unwrap() as usize);
                    out.extend(prev.iter().skip(i).take(n).cloned());
                }
                Some([item]) => out.push(item.clone()),
                _ => {}
            }
        }
        o.insert(k.clone(), Value::Array(out));
    }
    for k in p.get("del").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        o.remove(k);
    }
    Value::Object(o)
}

/// One SSE frame.
pub fn frame(event: &str, data: &Value) -> Vec<u8> {
    let mut v = format!("event: {event}\ndata: ").into_bytes();
    serde_json::to_writer(&mut v, data).ok();
    v.extend_from_slice(b"\n\n");
    v
}

/// Gzip for one connection: a single deflate stream, sync-flushed after every frame so the
/// browser can parse each frame at once.
pub struct Encoder(Option<GzEncoder<Vec<u8>>>);

impl Encoder {
    pub fn new(gzip: bool) -> Self {
        Self(gzip.then(|| GzEncoder::new(Vec::new(), flate2::Compression::new(6))))
    }
    pub fn encode(&mut self, raw: Vec<u8>) -> Bytes {
        let Some(z) = self.0.as_mut() else { return Bytes::from(raw) };
        if z.write_all(&raw).and_then(|_| z.flush()).is_err() {
            return Bytes::new();
        }
        Bytes::from(std::mem::take(z.get_mut()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn patch_roundtrips_and_is_small() {
        let w = |n: usize, s: &str| json!({ "name": format!("w{n}"), "state": s, "headline": "x".repeat(200) });
        let old = json!({
            "now": 1, "gone": true,
            "workers": (0..50).map(|i| w(i, "stopped")).collect::<Vec<_>>(),
            "chat": (0..300).map(|i| json!({ "ts": i, "text": "y".repeat(100) })).collect::<Vec<_>>(),
        });
        let mut ws: Vec<Value> = (0..50).map(|i| w(i, "stopped")).collect();
        ws[7] = w(7, "working");
        ws.remove(20);
        ws.insert(0, w(99, "working"));
        let mut chat: Vec<Value> = (1..300).map(|i| json!({ "ts": i, "text": "y".repeat(100) })).collect();
        chat.push(json!({ "ts": 300, "text": "new" }));
        let new = json!({ "now": 2, "workers": ws, "chat": chat });
        let p = patch(&old, &new).unwrap();
        assert_eq!(apply(&old, &p), new);
        assert!(p.to_string().len() < 1000, "{}", p.to_string().len());
        assert_eq!(p["del"], json!(["gone"]));
        assert!(patch(&new, &new).is_none());
        // Nothing in common: the whole array goes in `set`.
        let a = json!({ "l": [1, 2] });
        let b = json!({ "l": [3] });
        assert_eq!(patch(&a, &b).unwrap(), json!({ "set": { "l": [3] } }));
        assert_eq!(apply(&a, &patch(&a, &b).unwrap()), b);
        // Duplicate items copy fine.
        let a = json!({ "l": [1, 1, 2] });
        let b = json!({ "l": [1, 2, 1, 1, 2, 9] });
        assert_eq!(apply(&a, &patch(&a, &b).unwrap()), b);
    }

    #[test]
    fn live_keeps_last_20_ended_regardless_of_archive_window() {
        let mut ws: Vec<Value> = (1..=25)
            .map(|i| json!({ "name": format!("e{i}"), "state": "stopped", "updated": i * 1000, "archived": i <= 20 }))
            .collect();
        ws.push(json!({ "name": "active", "state": "working", "updated": 500 }));
        ws.push(json!({ "name": "rt", "state": "stopped", "routine": true, "archived": true, "updated": 999_999 }));
        let v = live_value(json!({ "workers": ws.clone(), "now": 1 }));
        assert_eq!(v["archivedCount"], 6); // 5 oldest stopped + 1 routine
        let kept: Vec<&str> = v["workers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["name"].as_str().unwrap())
            .collect();
        assert_eq!(kept.len(), 21); // 20 newest non-routine ended + 1 active
        assert!(kept.contains(&"active"));
        assert!(kept.contains(&"e6") && kept.contains(&"e25"));
        assert!(!kept.contains(&"e5") && !kept.contains(&"rt"));
        let arch = archive_value(Value::Array(ws));
        assert_eq!(arch.as_array().unwrap().len(), 21);
    }

    #[test]
    fn gzip_frames_decode_one_by_one() {
        let mut e = Encoder::new(true);
        let mut wire = Vec::new();
        for i in 0..3 {
            let f = frame("patch", &json!({ "set": { "now": i } }));
            let b = e.encode(f);
            assert!(!b.is_empty());
            wire.extend_from_slice(&b);
            // Everything so far decodes (sync flush), without the gzip trailer.
            let mut d = flate2::read::GzDecoder::new(&wire[..]);
            let mut out = String::new();
            let _ = d.read_to_string(&mut out);
            assert!(out.ends_with(&format!("{{\"set\":{{\"now\":{i}}}}}\n\n")), "{out}");
        }
        assert_eq!(Encoder::new(false).encode(b"x".to_vec()), Bytes::from_static(b"x"));
    }
}
