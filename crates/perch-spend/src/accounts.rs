//! Native session history selection and lineage-aware charge deduplication.
//! Parity port of `web/spend-accounts.ts` (`96f524f`).

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChargeKind {
    Assistant,
    Compaction,
    BranchSummary,
    CacheWarm,
}

impl ChargeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ChargeKind::Assistant => "assistant",
            ChargeKind::Compaction => "compaction",
            ChargeKind::BranchSummary => "branch_summary",
            ChargeKind::CacheWarm => "cache_warm",
        }
    }
}

/// `[id, time, usd, kind]` tuple matching the v3 `spend-index.json` row format.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Charge(pub String, pub String, pub f64, pub ChargeKind);

#[derive(Debug, Clone, PartialEq)]
pub struct NativeSession {
    pub path: String,
    pub local: bool,
    pub stale: bool,
    pub parent: Option<String>,
    /// Shared with the index's `FileIndex` (no copy per scan).
    pub rows: Arc<Vec<Charge>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HistorySelection {
    pub winner: NativeSession,
    pub conflict: bool,
}

/// One copy of each session. A divergent duplicate provides no evidence for unioning histories.
pub fn select_history(a: &NativeSession, b: &NativeSession) -> HistorySelection {
    let winner = if a.local != b.local {
        if a.local { a } else { b }
    } else if a.stale != b.stale {
        if a.stale { b } else { a }
    } else if a.path <= b.path {
        a
    } else {
        b
    };

    let same = a.parent == b.parent
        && a.rows.len() == b.rows.len()
        && a.rows.iter().zip(b.rows.iter()).all(|(r1, r2)| {
            r1.0 == r2.0 && r1.1 == r2.1 && r1.2 == r2.2 && r1.3 == r2.3
        });

    HistorySelection {
        winner: winner.clone(),
        conflict: !same,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NativeCharges {
    pub usd: f64,
    pub missing: usize,
    pub assistant: HashMap<String, f64>,
    /// Every counted charge (all kinds) by the session that holds its surviving claim: the
    /// per-owner split (own vs subagents) sums these, so it adds up to `usd` without double counts.
    pub by_session: HashMap<String, f64>,
}

#[derive(Debug, Clone, Copy)]
struct Claim<'a> {
    session: &'a str,
    depth: usize,
    cost: f64,
}

/// Dedupe across a proven lineage, including rows retained only in sibling forks.
/// Accepts sessions in deterministic insertion order (matching JS `Map`).
///
/// Memory (Rust rewrite): every key borrows from `sessions` instead of formatting strings, and
/// the claims of all keys live in one flat map, so a 100k-row home costs a few MB here instead
/// of ~70 MB. The TS keys `root:id:kind` and `root:id:when` are tuples here; ids and session ids
/// are `[A-Za-z0-9_-]` (validated on read), so the two forms identify the same things. Sums run
/// in the TS order (key insertion order, then `when` insertion order within a key).
pub fn native_charges(sessions: &[(String, NativeSession)]) -> NativeCharges {
    let by_id: HashMap<&str, &NativeSession> =
        sessions.iter().map(|(id, s)| (id.as_str(), s)).collect();

    let mut key_ix: HashMap<(&str, &str, ChargeKind), u32> = HashMap::new();
    let mut key_kind: Vec<ChargeKind> = Vec::new();
    let mut claim_count: Vec<u32> = Vec::new();
    let mut claims: HashMap<(u32, &str), Claim<'_>> = HashMap::new();
    let mut claim_order: Vec<(u32, &str)> = Vec::new();
    let mut kinds: HashMap<(&str, &str, &str), ChargeKind> = HashMap::new();
    let mut usd = 0.0_f64;
    let mut missing = 0usize;

    for (session, s) in sessions {
        let mut root = session.as_str();
        let mut parent = s.parent.as_deref().filter(|p| !p.is_empty());
        let mut depth = 0usize;
        let mut seen: HashSet<&str> = HashSet::new();
        seen.insert(session.as_str());

        while let Some(p) = parent {
            if depth >= 32 || seen.contains(p) {
                break;
            }
            let Some((&p, ancestor)) = by_id.get_key_value(p) else {
                break;
            };
            seen.insert(p);
            root = p;
            parent = ancestor.parent.as_deref().filter(|x| !x.is_empty());
            depth += 1;
        }

        // An unresolved lineage cannot prove that a charge is unique.
        if parent.is_some() {
            missing += 1;
            continue;
        }

        for Charge(id, when, cost, kind) in s.rows.iter() {
            let (id, when) = (id.as_str(), when.as_str());
            if !when.is_empty() {
                match kinds.get(&(root, id, when)) {
                    Some(&was) => {
                        if was != *kind {
                            missing += 1;
                        }
                    }
                    None => {
                        kinds.insert((root, id, when), *kind);
                    }
                }
            }

            let k = *key_ix.entry((root, id, *kind)).or_insert_with(|| {
                key_kind.push(*kind);
                claim_count.push(0);
                (key_kind.len() - 1) as u32
            });
            if let Some(old_claim) = claims.get_mut(&(k, when)) {
                if when.is_empty() || old_claim.cost != *cost || old_claim.session == session {
                    missing += 1;
                }
                // Prefer the shallowest copy; if only siblings survive, use a stable owner.
                // Conflicting prices are ambiguous: count at most the smaller estimate.
                if depth < old_claim.depth
                    || (depth == old_claim.depth && session.as_str() < old_claim.session)
                {
                    old_claim.session = session;
                    old_claim.depth = depth;
                    old_claim.cost = old_claim.cost.min(*cost);
                } else if *cost < old_claim.cost {
                    old_claim.cost = *cost;
                }
            } else {
                claim_order.push((k, when));
                claim_count[k as usize] += 1;
                claims.insert((k, when), Claim { session, depth, cost: *cost });
            }
        }
    }
    drop(kinds);
    drop(key_ix);

    // A key with several claims drops its undated one: no positive proof of a distinct call.
    for (k, &n) in claim_count.iter().enumerate() {
        if n > 1 && claims.remove(&(k as u32, "")).is_some() {
            missing += 1;
        }
    }
    claim_order.sort_by_key(|&(k, _)| k); // stable: keeps `when` insertion order per key
    let mut assistant: HashMap<String, f64> = HashMap::new();
    let mut by_session: HashMap<String, f64> = HashMap::new();
    for (k, when) in claim_order {
        if let Some(claim) = claims.get(&(k, when)) {
            usd += claim.cost;
            *by_session.entry(claim.session.to_string()).or_default() += claim.cost;
            if key_kind[k as usize] == ChargeKind::Assistant {
                match assistant.get_mut(claim.session) {
                    Some(v) => *v += claim.cost,
                    None => {
                        assistant.insert(claim.session.to_string(), claim.cost);
                    }
                }
            }
        }
    }

    NativeCharges {
        usd,
        missing,
        assistant,
        by_session,
    }
}
