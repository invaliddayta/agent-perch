//! Shared wire and on-disk data models for Agent Perch.
//! Zero OS dependencies — compiles identically on native Linux, Android JNI, and wasm32.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const BOSS: &str = "boss";
pub const REVIEW_COMMENT_MAX: usize = 4000;
pub const REVIEW_MAX_FILES: usize = 6;
pub const REVIEW_SLOTS: usize = 12;

// ---------------------------------------------------------------------------
// Agent & Status
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Boss,
    Worker,
}

/// Security sandbox profile for a Perch worker.
///
/// Built-in profiles:
/// - `none` (default): sandboxed via `bwrap` with code/build tools only.
/// - `host`: unsandboxed (for infra/system/deploy workers).
///
/// Additional custom profiles can be defined declaratively in `~/.perch/sandboxes.json`
/// using lowercase ASCII names (`[a-z0-9][a-z0-9_-]{0,31}`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Identity(String);

impl Identity {
    pub const BUILTIN: &'static [&'static str] = &["none", "host"];

    pub fn none() -> Self {
        Self("none".into())
    }

    pub fn host() -> Self {
        Self("host".into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn parse(s: &str) -> Option<Self> {
        let t = s.trim();
        let valid = !t.is_empty()
            && t.len() <= 32
            && t.bytes().next().is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            && t.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'));
        valid.then(|| Self(t.to_string()))
    }

    pub fn is_none(&self) -> bool {
        self.0 == "none"
    }

    pub fn is_host(&self) -> bool {
        self.0 == "host"
    }

    pub fn is_sandboxed(&self) -> bool {
        !self.is_host()
    }
}

impl Default for Identity {
    fn default() -> Self {
        Self::none()
    }
}

impl std::fmt::Display for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Identity {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| {
            format!("invalid sandbox profile `{s}`; expected lowercase letters, digits, dashes or underscores (max 32 chars)")
        })
    }
}

impl Serialize for Identity {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Identity {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).ok_or_else(|| serde::de::Error::custom(format!("invalid sandbox profile `{raw}`")))
    }
}

/// Declarative sandbox profile configuration (`~/.perch/sandboxes.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxConfig {
    /// Allowed top-level workspace roots under `$HOME` for scoped `none` write grants
    /// (default: `["projects", "workflows", "work"]`).
    #[serde(default)]
    pub workspace_roots: Vec<String>,
    /// Named sandbox profiles (`"none"` extends/overrides the default sandbox; custom names define new profiles).
    #[serde(default)]
    pub profiles: BTreeMap<String, SandboxProfile>,
}

/// A single `bwrap` sandbox profile.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxProfile {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Relative paths under `$HOME` bound read-only inside the sandbox.
    #[serde(default)]
    pub ro_binds: Vec<String>,
    /// Relative paths under `$HOME` bound read-write inside the sandbox.
    #[serde(default)]
    pub rw_binds: Vec<String>,
    /// Optional allowlist of executables from `~/.local/bin`.
    /// `None` mounts `~/.local/bin` read-only as-is; `Some(list)` stages only listed entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bins: Option<Vec<String>>,
    /// Optional allowlist of skills from `~/.pi/agent/skills`.
    /// `None` mounts `~/.pi/agent/skills` read-only as-is; `Some(list)` stages only listed entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<Vec<String>>,
    /// Relative paths under `$XDG_RUNTIME_DIR` to bind into the sandbox (e.g. scoped broker sockets).
    #[serde(default)]
    pub runtime_binds: Vec<RuntimeBind>,
    /// Bind Wayland/compositor sockets from `$XDG_RUNTIME_DIR` when true (default: false).
    #[serde(default)]
    pub wayland: bool,
    /// Hide `~/.ssh` when running on a remote node host (`PERCH_NODE=1`; defaults to `true` for `none`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hide_ssh_on_nodes: Option<bool>,
    /// Hide `~/.ssh` unconditionally inside this profile (default: false).
    #[serde(default)]
    pub hide_ssh: bool,
    /// Environment variables to set inside the sandbox (`$XDG_RUNTIME_DIR` and `$HOME` are expanded).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Environment variables to unset inside the sandbox before applying `env`.
    #[serde(default)]
    pub unset_env: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeBind {
    /// Relative path under `$XDG_RUNTIME_DIR` on the host.
    pub from: String,
    /// Relative path under `$XDG_RUNTIME_DIR` inside the sandbox (defaults to `from`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Bind read-only instead of read-write (default: false).
    #[serde(default)]
    pub ro: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Working,
    Idle,
    Asking,
    Done,
    Error,
    Stopped,
    Dead,
    Offline,
}

impl State {
    pub fn as_str(&self) -> &'static str {
        match self {
            State::Working => "working",
            State::Idle => "idle",
            State::Asking => "asking",
            State::Done => "done",
            State::Error => "error",
            State::Stopped => "stopped",
            State::Dead => "dead",
            State::Offline => "offline",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, State::Done | State::Stopped | State::Dead)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveTool {
    pub name: String,
    pub since: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub name: String,
    pub role: Role,
    pub state: State,
    #[serde(default)]
    pub headline: String,
    #[serde(default)]
    pub milestones: Vec<String>,
    #[serde(default)]
    pub completed: usize,
    #[serde(default)]
    pub started: u64,
    #[serde(default)]
    pub updated: u64,
    #[serde(default)]
    pub heartbeat: u64,
    #[serde(default)]
    pub pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmux: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(default)]
    pub cost: f64,
    #[serde(default)]
    pub tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ctx_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ctx_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ctx_limit: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compacted: Option<u64>,
    #[serde(default)]
    pub activity: Vec<u32>,
    #[serde(default)]
    pub activity_at: u64,
    #[serde(default)]
    pub pending: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<ActiveTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caps: Option<Vec<String>>,
    #[serde(rename = "where", skip_serializing_if = "Option::is_none")]
    pub where_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<Identity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offline: Option<String>,
    /// True for scheduled routine workers (`perch spawn --routine`): self-end cleanly and archive immediately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routine: Option<bool>,
    /// Computed web-state fields (omitted when written to status.json).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mail: Option<Vec<Mail>>,
    /// Computed: live background work owned by this agent (background jobs + async subagents).
    /// requirement). A worker whose Pi is idle but has any of these is shown as waiting, never idle.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<Background>,
    /// Computed: what the pi-subagents children this agent launched have spent (USD), from the
    /// spend index. `cost` is the agent's own session only (Rust-only; TS left children out).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_cost: Option<f64>,
}

/// Live background work of one agent: async pi-subagents children still running and
/// `job run` jobs still running or queued.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Background {
    pub subagents: u32,
    pub jobs: u32,
    #[serde(default)]
    pub queued_jobs: u32,
    /// The jobs behind `jobs` + `queued_jobs`, oldest first (at most `JOB_LIST_MAX`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub job_list: Vec<JobRef>,
}

/// At most this many jobs per agent in `Background.job_list`; the counts stay exact.
pub const JOB_LIST_MAX: usize = 8;

/// One running or queued `job run` job of an agent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobRef {
    /// `job run --name` (the job's `N`).
    pub name: String,
    /// Waiting in the queue (GPU jobs wait for VRAM), not yet started.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub queued: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gpu: bool,
    /// Epoch ms since it started (queued: since it was queued).
    pub since: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mail {
    pub id: String,
    pub from: String,
    pub kind: MsgKind,
    pub text: String,
    pub ts: u64,
    pub state: String, // "queued" | "picked" | "held"
    pub since: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEvent {
    pub ts: u64,
    pub state: State,
    pub headline: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitInfo {
    pub code: i32,
    pub ts: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Presence {
    pub pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmux: Option<String>,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub started: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdoptTrigger {
    pub name: String,
}

// ---------------------------------------------------------------------------
// Messages, Picked & Receipts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MsgKind {
    #[default]
    Message,
    Answer,
    Stop,
    End,
    Question,
    Settled,
    Done,
    Error,
    User,
    Tap,
    UserAnswer,
    Settings,
    Adopted,
    Notice,
    Notify,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Msg {
    pub id: String,
    pub ts: u64,
    pub from: String,
    pub kind: MsgKind,
    pub text: String,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub ref_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub urgent: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Map<String, serde_json::Value>>,
}

impl Msg {
    /// A message for `send_msg`, which gives it an id and ts.
    pub fn new(from: impl Into<String>, kind: MsgKind, text: impl Into<String>) -> Self {
        Msg { from: from.into(), kind, text: text.into(), ..Default::default() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Picked {
    #[serde(flatten)]
    pub msg: Msg,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picked_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expect: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tries: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub id: String,
    pub state: String, // "picked" | "landed" | "held" | "again" | "dropped"
    pub at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

// ---------------------------------------------------------------------------
// Chat & Questions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatFile {
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatLine {
    pub ts: u64,
    pub from: String, // "user" | "boss" | "act"
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub ref_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<ChatFile>>,
}

/// A chat line as the dashboard gets it: plus the attachments (image or file names) that the
/// upload retention sweep has deleted, which the UI shows as "expired".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatView {
    #[serde(flatten)]
    pub line: ChatLine,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expired: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    pub ts: u64,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub how: Option<String>, // "button" | "chat" | "moot"
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub id: String,
    pub ts: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    pub question: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answered: Option<QuestionAnswer>,
}

// ---------------------------------------------------------------------------
// Settings, Models & Install
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelChoice {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub thinking: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerModel {
    pub model: String,
    #[serde(default)]
    pub thinking: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SttSettings {
    #[serde(default = "default_true")]
    pub keep_audio: bool,
}

impl Default for SttSettings {
    fn default() -> Self {
        Self { keep_audio: true }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetrySettings {
    #[serde(default = "default_true")]
    pub keep: bool,
}

impl Default for TelemetrySettings {
    fn default() -> Self {
        Self { keep: true }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt: Option<SttSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<TelemetrySettings>,
    #[serde(default)]
    pub boss: ModelChoice,
    #[serde(default)]
    pub worker: ModelChoice,
    #[serde(default)]
    pub worker_models: Vec<WorkerModel>,
    #[serde(default)]
    pub user_name: String,
    /// One-line kill switch: when true, `spawn` treats every identity as `host` (unsandboxed).
    #[serde(default, skip_serializing_if = "is_false")]
    pub force_host_identity: bool,
    /// Enable broker-backed mounts for new sandboxed launches after the pinned runner is installed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub job_broker: bool,
    /// Minutes of no session.jsonl growth while working before alerting boss and worker (0 disables; None = default 20).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stall_alert_minutes: Option<u64>,
    /// Default grace period in seconds before a missed one-off schedule gets a "LATE by X" prefix (default 7200 = 2 h).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_grace_sec: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableModel {
    pub id: String,
    pub provider: String,
    pub name: String,
    #[serde(default)]
    pub reasoning: bool,
    #[serde(default)]
    pub thinking: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelsFile {
    pub updated: u64,
    pub models: Vec<AvailableModel>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallOptions {
    pub host: String,
    pub port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostnames: Option<String>,
}

// ---------------------------------------------------------------------------
// Hardware & Nodes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Battery {
    pub pct: f64,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watts: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mins: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ac: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Gpu {
    pub name: String,
    pub util: f64,
    pub used: f64,
    pub total: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watts: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cap: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temp: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsedTotal {
    pub used: f64,
    pub total: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FreeTotal {
    pub free: f64,
    pub total: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TempReading {
    pub c: f64,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PowerReading {
    pub watts: f64,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hw {
    pub at: u64,
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub cpu: f64,
    pub cores: u32,
    pub load: f64,
    pub mem: UsedTotal,
    pub swap: UsedTotal,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temp: Option<TempReading>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk: Option<FreeTotal>,
    pub uptime: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub power: Option<PowerReading>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pkg: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bat: Option<Battery>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu: Option<Gpu>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeState {
    #[serde(rename = "on")]
    On,
    #[serde(rename = "off")]
    Off,
    #[serde(rename = "unreachable")]
    Unreachable,
    #[serde(rename = "not allowed")]
    NotAllowed,
    #[serde(rename = "host key changed")]
    HostKeyChanged,
    #[serde(rename = "error")]
    Error,
}

impl NodeState {
    pub fn as_str(&self) -> &'static str {
        match self {
            NodeState::On => "on",
            NodeState::Off => "off",
            NodeState::Unreachable => "unreachable",
            NodeState::NotAllowed => "not allowed",
            NodeState::HostKeyChanged => "host key changed",
            NodeState::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    pub name: String,
    pub target: String,
    pub port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeAgentLiveness {
    pub running: bool,
    pub tmux: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeLive {
    pub state: NodeState,
    pub at: u64,
    pub since: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agents: Option<BTreeMap<String, NodeAgentLiveness>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sessions: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hw: Option<Hw>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentNodeRef {
    pub node: String,
}

// ---------------------------------------------------------------------------
// Reviews & Private Feedback
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewAsset {
    pub name: String,
    pub size: u64,
    pub kind: String, // "video" | "audio" | "image" | "model"
    pub mime: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub id: String,
    pub title: String,
    pub request: String,
    pub source: String,
    pub at: u64,
    pub files: Vec<ReviewAsset>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewed: Option<Vec<usize>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewFeedbackReceipt {
    pub digest: String,
    pub ts: u64,
    pub source: String,
    pub title: String,
    pub file_name: String,
    /// Agent inbox that received `review-<id>-<index>` (source worker or `"boss"`).
    /// Absent in receipts written before direct routing (defaults to `"boss"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_to: Option<String>,
    /// Worker-readable hardlink staged under `media/` or `files/` for direct delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_path: Option<String>,
}

// ---------------------------------------------------------------------------
// Spend & Usage
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpendOwner {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offline: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexedSpend {
    pub usd: f64,
    pub missing: usize,
    pub pending: usize,
    pub stale_inputs: usize,
    pub mirrors: usize,
    pub at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpendIndexStatus {
    Unavailable,
    Scanning,
    Stale,
    Partial,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpendSnapshot {
    pub usd: Option<f64>,
    pub missing: usize,
    pub pending: usize,
    pub stale_inputs: usize,
    pub mirrors: usize,
    pub offline: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    pub index: SpendIndexStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageWindow {
    pub percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageDetail {
    pub label: String,
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subscription {
    pub id: String,   // "claude" | "chatgpt" | "mistral" | "gemini"
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub status: String, // "ok" | "expired" | "unavailable" | "none" | "loading"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub five_hour: Option<UsageWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub week: Option<UsageWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowance: Option<UsageWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_reached: Option<bool>,
    #[serde(default)]
    pub details: Vec<UsageDetail>,
}

// ---------------------------------------------------------------------------
// Approvals, Vault, Leases & Push Notifications
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalState {
    Open,
    Approved,
    Denied,
    Withdrawn,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalAnswer {
    pub a: String,
    pub sig: String,
    pub by: String,
    pub at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalNotified {
    pub by: String,
    pub shown: bool,
    pub at: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Approval {
    pub id: String,
    pub b: String,
    pub sig: String,
    pub req: serde_json::Map<String, serde_json::Value>,
    pub created: u64,
    pub expires: u64,
    pub state: ApprovalState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<ApprovalAnswer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notified: Option<Vec<ApprovalNotified>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApprovalSummary {
    pub id: String,
    pub worker: String,
    pub host: String,
    pub entry: String,
    pub attr: String,
    pub purpose: String,
    pub created: u64,
    pub expires: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Only the laptop can answer it: the phone holds no (unexpired) blob for the entry yet.
    #[serde(rename = "laptopOnly", skip_serializing_if = "Option::is_none")]
    pub laptop_only: Option<bool>,
    pub grants: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub id: String,
    pub host: String,
    pub entry: String,
    pub expires: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub only: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revoking: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotifyKind {
    Question,
    Approval,
    Boss,
    Finished,
    Dead,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyEvent {
    pub id: u64,
    pub at: u64,
    pub kind: NotifyKind,
    pub tag: String,
    pub title: String,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
}

// ---------------------------------------------------------------------------
// Dashboard State Snapshot (/api/state & SSE /api/events)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryInfo {
    /// As TS `recoveryState()`: the record (`recoveries/<target>.json`) plus state and active.
    pub target: String,
    pub worker: String,
    pub created: u64,
    pub model: String,
    pub thinking: String,
    pub info: String,
    pub backup: String,
    pub state: String,
    pub active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthCheck {
    pub id: String,
    pub status: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceHealth {
    pub host: String,
    pub at: u64,
    pub status: String,
    pub summary: String,
    #[serde(default)]
    pub checks: Vec<HealthCheck>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceView {
    pub name: String,
    pub local: bool,
    pub state: NodeState,
    /// Nodes only, once seen (TS: `live?.since`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Nodes only: the workers placed there (sorted; TS used raw readdir order).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hw: Option<Hw>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watts: Option<f64>,
    #[serde(default)]
    pub hist: Vec<Vec<Option<f64>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<DeviceHealth>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceView {
    pub name: String,
    pub state: String, // "ok" | "offline" | "pending"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
/// A tmux session perch does not manage (`web/server.ts` `unmanaged`): the tmux fields
/// (`ext/tmux.ts` `TmuxSession`, times in ms) plus the pi presences that can be adopted from it
/// and a pending adoption.
pub struct UnmanagedSession {
    pub name: String,
    /// Foreground command of the active pane; `pi` when a shell runs pi (a script started it).
    pub command: String,
    pub path: String,
    /// The pane's pid.
    pub pid: u32,
    pub created: u64,
    pub activity: u64,
    pub adoptable: Vec<Presence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingAdoptView>,
}

/// `pendingAdopts.get(session)` in `web/server.ts`: an adoption waiting for pi's `/reload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAdoptView {
    pub name: String,
    pub since: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhoneAppView {
    pub device: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub seen: u64,
    /// Open push streams of this device (a count, as in TS).
    pub connected: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub now: u64,
    pub home: String,
    pub host: String,
    pub user: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub boss: Option<Status>,
    pub boss_tmux: bool,
    pub spend: SpendSnapshot,
    pub workers: Vec<Status>,
    pub recoveries: Vec<RecoveryInfo>,
    pub devices: Vec<DeviceView>,
    pub apps: Vec<PhoneAppView>,
    pub resources: Vec<ResourceView>,
    pub questions: Vec<Question>,
    pub reviews: Vec<Review>,
    pub chat: Vec<ChatView>,
    pub unmanaged: Vec<UnmanagedSession>,
    pub timeline: BTreeMap<String, Vec<(u64, u64, String)>>,
    pub window: u64,
    pub usage: Vec<Subscription>,
    pub upload_max: u64,
    pub approvals: Vec<PendingApprovalSummary>,
    pub leases: Vec<Lease>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schedules: Vec<ScheduleEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secure_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleKind {
    Message,
    Spawn,
}

impl ScheduleKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ScheduleKind::Message => "message",
            ScheduleKind::Spawn => "spawn",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleSpawn {
    pub brief: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_runs: Option<u32>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub gpu: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_hours: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleFireResult {
    pub at: u64,
    pub scheduled_for: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub skipped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub late_ms: Option<u64>,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawned: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub kind: ScheduleKind,
    /// Worker name or `"boss"` (for `Spawn`, the routine name prefix, e.g. `"daily-audit"`).
    pub target: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    /// One-off scheduled time in Unix ms (`Some` for one-offs; `None` for recurring).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    /// Systemd `OnCalendar` spec (`Some` for recurring; `None` for one-offs). Multiple specs may be separated with `;`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every: Option<String>,
    /// Next scheduled fire in Unix ms (`None` once a one-off has fired or entry is disabled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_fire: Option<u64>,
    /// Upcoming fire timestamps (Unix ms) populated for dashboard detail views; not persisted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next_runs: Vec<u64>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Catch up missed recurring runs once after downtime/reboot.
    #[serde(default = "default_true")]
    pub catch_up: bool,
    /// Grace period in seconds before a missed one-off gets a `LATE by X` prefix (None = default 7200 s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub created_by: String,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn: Option<ScheduleSpawn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fire: Option<ScheduleFireResult>,
    #[serde(default)]
    pub fire_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "op")]
pub enum ScheduleOp {
    Create {
        op_id: String,
        agent: String,
        entry: ScheduleEntry,
    },
    Cancel {
        op_id: String,
        agent: String,
        id: String,
    },
}

impl ScheduleOp {
    pub fn op_id(&self) -> &str {
        match self {
            ScheduleOp::Create { op_id, .. } | ScheduleOp::Cancel { op_id, .. } => op_id,
        }
    }

    pub fn agent(&self) -> &str {
        match self {
            ScheduleOp::Create { agent, .. } | ScheduleOp::Cancel { agent, .. } => agent,
        }
    }
}
