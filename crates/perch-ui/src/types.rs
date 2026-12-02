//! The dashboard snapshot as the page reads it (`/api/events` "state" events, `web/src/store.ts`).
//!
//! Deliberately lenient: every field has a default so an older or newer server (rollback, a
//! phone that keeps the page open for days) never breaks parsing. The shapes follow the TS
//! server's JSON (`Unmanaged`, `Recovery`, `Device.hist` …), which is what `perch-web` serves.

use crate::json::{self, FromJson, Value, json_struct};
use perch_types::{Background, JobRef};

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Tool {
        pub name: String,
        pub since: f64,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Mail {
        pub from: String,
        pub kind: String,
        pub text: String,
        pub ts: f64,
        pub state: String,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Status {
        pub name: String,
        pub state: String,
        pub headline: String,
        pub milestones: Vec<String>,
        pub completed: usize,
        pub started: f64,
        pub updated: f64,
        pub tmux: Option<String>,
        pub model: Option<String>,
        pub thinking: Option<String>,
        pub cost: f64,
        pub context: Option<f64>,
        pub ctx_tokens: Option<f64> = "ctxTokens",
        pub ctx_window: Option<f64> = "ctxWindow",
        pub ctx_limit: Option<f64> = "ctxLimit",
        pub compacted: Option<f64>,
        pub activity: Vec<f64>,
        pub error: Option<String>,
        pub tool: Option<Tool>,
        pub node: Option<String>,
        pub identity: Option<String>,
        pub offline: Option<String>,
        pub where_dir: Option<String> = "where",
        pub mail: Option<Vec<Mail>>,
        pub routine: Option<bool>,
        pub archived: Option<bool>,
        /// Rust-rewrite addition: live async subagents and `job run` jobs of this agent.
        pub background: Option<Background>,
        /// Rust-only: what this agent's pi-subagents children spent (USD); `cost` is its own.
        pub subagent_cost: Option<f64> = "subagentCost",
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Question {
        pub id: String,
        pub ts: f64,
        pub worker: Option<String>,
        pub question: String,
        pub options: Option<Vec<String>>,
        pub context: Option<String>,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default, PartialEq)]
    pub struct ChatFile {
        pub name: String,
        pub size: f64,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct ChatLine {
        pub ts: f64,
        pub from: String,
        pub text: String,
        pub worker: Option<String>,
        pub via: Option<String>,
        pub ref_id: Option<String> = "ref",
        pub images: Option<Vec<String>>,
        pub files: Option<Vec<ChatFile>>,
        /// Attachments the server's upload retention deleted (shown as "expired").
        pub expired: Vec<String>,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Unmanaged {
        pub name: String,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Recovery {
        pub target: String,
        pub worker: String,
        pub created: f64,
        pub model: String,
        pub thinking: String,
        pub backup: String,
        pub state: String,
        pub active: bool,
        pub error: Option<String>,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct UsedTotal {
        pub used: f64,
        pub total: f64,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Temp {
        pub c: f64,
        pub label: String,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Disk {
        pub free: f64,
        pub total: f64,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Power {
        pub label: String,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Bat {
        pub pct: f64,
        pub status: String,
        pub watts: Option<f64>,
        pub mins: Option<f64>,
        pub ac: Option<bool>,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Gpu {
        pub name: String,
        pub util: f64,
        pub used: f64,
        pub total: f64,
        pub watts: Option<f64>,
        pub cap: Option<f64>,
        pub temp: Option<f64>,
        pub shared: Option<bool>,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Hw {
        pub at: f64,
        pub model: Option<String>,
        pub cpu: f64,
        pub cores: f64,
        pub load: f64,
        pub mem: UsedTotal,
        pub swap: UsedTotal,
        pub temp: Option<Temp>,
        pub disk: Option<Disk>,
        pub uptime: f64,
        pub power: Option<Power>,
        pub pkg: Option<f64>,
        pub bat: Option<Bat>,
        pub gpu: Option<Gpu>,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct HealthCheck {
        pub id: String,
        pub status: String,
        pub summary: String,
        pub detail: Option<String>,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct DeviceHealth {
        pub host: String,
        pub at: f64,
        pub status: String,
        pub summary: String,
        pub checks: Vec<HealthCheck>,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Device {
        pub name: String,
        pub local: bool,
        pub state: String,
        /// Since when it has been in this state (unreachable devices).
        pub since: Option<f64>,
        pub why: Option<String>,
        pub target: Option<String>,
        pub note: Option<String>,
        pub agents: Option<Vec<String>>,
        pub hw: Option<Hw>,
        pub watts: Option<f64>,
        /// `[time, CPU %, memory %, °C, W, GPU %]`, later values may be null.
        pub hist: Vec<Vec<Option<f64>>>,
        pub health: Option<DeviceHealth>,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Resource {
        pub name: String,
        pub state: String,
        pub at: Option<f64>,
        pub why: Option<String>,
        pub data: Option<Value>,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Spend {
        pub usd: Option<f64>,
        pub missing: f64,
        pub mirrors: f64,
        pub offline: f64,
        pub pending: f64,
        pub stale_inputs: f64 = "staleInputs",
        pub index: String,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct UsageWindow {
        pub percent: Option<f64>,
        pub resets_at: Option<f64> = "resetsAt",
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct UsageDetail {
        pub label: String,
        pub value: String,
        pub percent: Option<f64>,
        pub resets_at: Option<f64> = "resetsAt",
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Subscription {
        pub id: String,
        pub name: String,
        pub plan: Option<String>,
        pub status: String,
        pub error: Option<String>,
        pub at: Option<f64>,
        pub five_hour: Option<UsageWindow> = "fiveHour",
        pub week: Option<UsageWindow>,
        pub allowance: Option<UsageWindow>,
        pub limit_reached: Option<bool> = "limitReached",
        pub details: Vec<UsageDetail>,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct ReviewFile {
        pub name: String,
        pub size: f64,
        pub kind: String,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Review {
        pub id: String,
        pub title: String,
        pub request: String,
        pub source: String,
        pub files: Vec<ReviewFile>,
        pub reviewed: Option<Vec<usize>>,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct PendingApproval {
        pub id: String,
        pub worker: String,
        pub host: String,
        pub entry: String,
        pub purpose: String,
        pub created: f64,
        pub test: Option<bool>,
        pub kind: Option<String>,
        pub laptop_only: Option<bool> = "laptopOnly",
        pub grants: Option<String>,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Lease {
        pub id: String,
        pub host: String,
        pub worker: String,
        pub entry: String,
        pub expires: f64,
        pub only: Option<String>,
        pub on: Option<Vec<String>>,
        pub revoking: Option<bool>,
        pub stale: Option<bool>,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct ScheduleSpawn {
        pub brief: String,
        pub node: Option<String>,
        pub identity: Option<String>,
        pub model: Option<String>,
        pub thinking: Option<String>,
        pub keep_runs: Option<f64> = "keepRuns",
        pub gpu: bool,
        pub quiet_hours: Option<String> = "quietHours",
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct ScheduleFireResult {
        pub at: f64,
        pub scheduled_for: f64 = "scheduledFor",
        pub ok: bool,
        pub skipped: bool,
        pub late_ms: Option<f64> = "lateMs",
        pub detail: String,
        pub spawned: Option<String>,
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct ScheduleEntry {
        pub id: String,
        pub label: Option<String>,
        pub kind: String,
        pub target: String,
        pub message: String,
        pub at: Option<f64>,
        pub every: Option<String>,
        pub next_fire: Option<f64> = "nextFire",
        pub next_runs: Option<Vec<f64>> = "nextRuns",
        pub enabled: bool,
        pub catch_up: bool = "catchUp",
        pub created_by: String = "createdBy",
        pub created_at: f64 = "createdAt",
        pub spawn: Option<ScheduleSpawn>,
        pub last_fire: Option<ScheduleFireResult> = "lastFire",
        pub fire_count: f64 = "fireCount",
    }
}

json_struct! {
    #[derive(Debug, Clone, Default)]
    pub struct Snapshot {
        pub now: f64,
        pub home: String,
        pub host: Option<String>,
        pub version: Option<String>,
        pub boss: Option<Status>,
        pub boss_tmux: bool = "bossTmux",
        pub workers: Vec<Status>,
        pub spend: Option<Spend>,
        pub recoveries: Option<Vec<Recovery>>,
        pub questions: Vec<Question>,
        pub reviews: Option<Vec<Review>>,
        pub schedules: Option<Vec<ScheduleEntry>>,
        pub chat: Vec<ChatLine>,
        pub unmanaged: Vec<Unmanaged>,
        pub usage: Option<Vec<Subscription>>,
        pub devices: Option<Vec<Device>>,
        pub resources: Option<Vec<Resource>>,
        pub secure_url: Option<String> = "secureUrl",
        pub upload_max: Option<f64> = "uploadMax",
        pub approvals: Option<Vec<PendingApproval>>,
        pub leases: Option<Vec<Lease>>,
        /// Archived workers the live stream leaves out (`GET /api/archive` has them).
        pub archived_count: f64 = "archivedCount",
    }
}

impl Snapshot {
    pub fn parse(json: &str) -> Result<Snapshot, String> {
        json::from_str(json).map_err(|e| e.to_string())
    }
}

/// `perch_types::Background` (serde: `subagents`/`jobs` required, `queuedJobs`/`jobList` defaulted).
impl FromJson for Background {
    fn from_json(v: Value) -> Result<Self, json::Error> {
        let mut m = json::Fields::new(v)?;
        let r = Background {
            subagents: m.required("subagents"),
            jobs: m.required("jobs"),
            queued_jobs: m.field("queuedJobs"),
            job_list: m.field("jobList"),
        };
        m.done(r)
    }
}

/// `perch_types::JobRef` (`name`/`since` required, flags defaulted).
impl FromJson for JobRef {
    fn from_json(v: Value) -> Result<Self, json::Error> {
        let mut m = json::Fields::new(v)?;
        let r = JobRef { name: m.required("name"), queued: m.field("queued"), gpu: m.field("gpu"), since: m.required("since") };
        m.done(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_and_unknown_fields() {
        let s = Snapshot::parse(r#"{"now":5,"home":"/h","boss":null,"bossTmux":false,"workers":[],"questions":[],"chat":[],"unmanaged":[],"timeline":{},"window":43200000,"extra":1}"#).unwrap();
        assert_eq!(s.now, 5.0);
        assert!(s.boss.is_none());
        let s = Snapshot::parse(r#"{"workers":[{"name":"a","state":"idle","background":{"subagents":2,"jobs":1}}],"devices":[{"name":"x","local":true,"state":"on","hist":[[1,2,3,null,null,null]],"health":{"host":"x","at":1234,"status":"warn","summary":"disk: / 88%","checks":[{"id":"disk","status":"warn","summary":"/ 88%"}]}}],"timeline":{"a":[[1,2,"working"]]}}"#).unwrap();
        assert_eq!(s.workers[0].background.as_ref().unwrap().subagents, 2);
        let dev = &s.devices.unwrap()[0];
        assert_eq!(dev.hist[0][3], None);
        let dh = dev.health.as_ref().unwrap();
        assert_eq!((dh.status.as_str(), dh.checks[0].id.as_str()), ("warn", "disk"));
        // perch_types::Background: subagents/jobs required (as with serde), queuedJobs defaulted
        assert!(Snapshot::parse(r#"{"workers":[{"background":{"subagents":2}}]}"#).is_err());
        let s = Snapshot::parse(
            r#"{"workers":[{"background":{"subagents":2,"jobs":1,"queuedJobs":4}}]}"#,
        )
        .unwrap();
        assert_eq!(s.workers[0].background.as_ref().unwrap().queued_jobs, 4);
        let s = Snapshot::parse(
            r#"{"workers":[{"background":{"subagents":0,"jobs":0,"queuedJobs":1,"jobList":[{"name":"t","queued":true,"gpu":true,"since":5}]}}]}"#,
        )
        .unwrap();
        let j = &s.workers[0].background.as_ref().unwrap().job_list[0];
        assert_eq!((j.name.as_str(), j.queued, j.gpu, j.since), ("t", true, true, 5));
        assert!(Snapshot::parse(r#"{"workers":[{"name":null}]}"#).is_err());
    }
}
