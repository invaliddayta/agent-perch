//! NDJSON wire protocol between `pi-ext/perch.ts` (host) and `perch ext-bridge` (Rust engine).

use perch_types::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RememberedRole {
    pub role: Role,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsageSnapshot {
    pub tokens: Option<u64>,
    pub context_window: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEntrySummary {
    #[serde(rename = "type")]
    pub entry_type: String,
    #[serde(default)]
    pub timestamp: Option<u64>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub cost_total: Option<f64>,
    #[serde(default)]
    pub total_tokens: Option<u64>,
    #[serde(default)]
    pub has_usage: bool,
    #[serde(default)]
    pub stop_reason: Option<String>,
}

/// One user message of the session, with its timestamp (ms), for the landed check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionText {
    #[serde(default)]
    pub ts: u64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageData {
    pub data: String,
    pub mime_type: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDef {
    pub name: String,
    pub label: String,
    pub description: String,
    pub prompt_snippet: String,
    pub parameters: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WidgetSegment {
    pub fg: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WidgetLine {
    pub segments: Vec<WidgetSegment>,
}

/// Messages sent from `pi-ext/perch.ts` to `perch ext-bridge` over stdin (one JSON object per line).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostMessage {
    #[serde(rename_all = "camelCase")]
    Init {
        pid: u32,
        ppid: u32,
        uptime_ms: u64,
        #[serde(default)]
        env_role: Option<String>,
        #[serde(default)]
        env_name: Option<String>,
        #[serde(default)]
        env_dormant: Option<String>,
        #[serde(default)]
        recalled_role: Option<RememberedRole>,
        #[serde(default)]
        tmux_session: Option<String>,
        #[serde(default)]
        columns: Option<usize>,
    },
    #[serde(rename_all = "camelCase")]
    SessionStart {
        cwd: String,
        #[serde(default)]
        session_file: Option<String>,
        #[serde(default)]
        session_name: Option<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        thinking: Option<String>,
        #[serde(default)]
        has_ui: bool,
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        context_usage: Option<ContextUsageSnapshot>,
        #[serde(default)]
        entries: Vec<SessionEntrySummary>,
        #[serde(default)]
        branch: Vec<SessionEntrySummary>,
        #[serde(default)]
        available_models: Vec<AvailableModel>,
        #[serde(default)]
        columns: Option<usize>,
    },
    #[serde(rename_all = "camelCase")]
    SessionShutdown {
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        signal: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    BeforeAgentStart {
        id: String,
        cwd: String,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        thinking: Option<String>,
        #[serde(default)]
        is_idle: bool,
        #[serde(default)]
        has_pending: bool,
    },
    #[serde(rename_all = "camelCase")]
    AgentStart {
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        is_idle: bool,
        #[serde(default)]
        has_pending: bool,
    },
    #[serde(rename_all = "camelCase")]
    AgentSettled {
        #[serde(default)]
        aborted: bool,
        #[serde(default)]
        is_idle: bool,
        #[serde(default)]
        has_pending: bool,
        #[serde(default)]
        session_texts: Vec<SessionText>,
    },
    #[serde(rename_all = "camelCase")]
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        #[serde(default)]
        command: Option<String>,
        #[serde(default)]
        parent_tool_call_id: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    ToolExecutionEnd {
        tool_call_id: String,
    },
    #[serde(rename_all = "camelCase")]
    MessageEnd {
        role: String,
        #[serde(default)]
        text: String,
        #[serde(default)]
        images: Vec<ImageData>,
        #[serde(default)]
        stop_reason: Option<String>,
        #[serde(default)]
        error_message: Option<String>,
        #[serde(default)]
        cost_total: f64,
        #[serde(default)]
        total_tokens: u64,
        #[serde(default)]
        context_usage: Option<ContextUsageSnapshot>,
        #[serde(default)]
        branch: Vec<SessionEntrySummary>,
    },
    #[serde(rename_all = "camelCase")]
    SessionCompact {
        #[serde(default)]
        context_usage: Option<ContextUsageSnapshot>,
        #[serde(default)]
        branch: Vec<SessionEntrySummary>,
    },
    #[serde(rename_all = "camelCase")]
    ModelSelect {
        model: String,
    },
    #[serde(rename_all = "camelCase")]
    ThinkingLevelSelect {
        level: String,
    },
    #[serde(rename_all = "camelCase")]
    Signal {
        signal: String,
    },
    #[serde(rename_all = "camelCase")]
    ToolCall {
        id: String,
        name: String,
        #[serde(default)]
        params: serde_json::Value,
        #[serde(default)]
        available_models: Option<Vec<AvailableModel>>,
    },
    #[serde(rename_all = "camelCase")]
    StateReport {
        #[serde(default)]
        is_idle: bool,
        #[serde(default)]
        has_pending: bool,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        thinking: Option<String>,
        #[serde(default)]
        session_file: Option<String>,
        #[serde(default)]
        session_name: Option<String>,
        #[serde(default)]
        columns: Option<usize>,
        #[serde(default)]
        session_texts: Option<Vec<SessionText>>,
    },
    #[serde(rename_all = "camelCase")]
    CacheWarmingQuery {
        id: String,
    },
    #[serde(rename_all = "camelCase")]
    ModelsUpdate {
        #[serde(default)]
        available_models: Vec<AvailableModel>,
    },
}

/// Commands emitted from `perch ext-bridge` to `pi-ext/perch.ts` over stdout (one JSON object per line).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum BridgeCommand {
    #[serde(rename_all = "camelCase")]
    Ready {
        mode: String, // "boss" | "worker" | "dormant" | "none"
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_retention: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        remember_role: Option<RememberedRole>,
        tools: Vec<ToolDef>,
        done_flag: bool,
    },
    #[serde(rename_all = "camelCase")]
    BeforeAgentStartReply {
        id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        system_prompt_section: Option<String>,
        /// The boss's live section (`perch_workers`), kept apart from the static one so pi
        /// re-sends only this part when a worker changes.
        #[serde(skip_serializing_if = "Option::is_none")]
        workers_section: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    ToolResult {
        id: String,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    CacheWarmingReply {
        id: String,
        done: bool,
    },
    #[serde(rename_all = "camelCase")]
    DoneFlag {
        done: bool,
    },
    #[serde(rename_all = "camelCase")]
    Deliver {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageData>,
        urgent: bool,
    },
    Abort,
    Shutdown,
    #[serde(rename_all = "camelCase")]
    SetModel {
        provider: String,
        id: String,
    },
    #[serde(rename_all = "camelCase")]
    SetThinking {
        level: String,
    },
    #[serde(rename_all = "camelCase")]
    SetStatus {
        key: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    SetWidget {
        key: String,
        lines: Vec<WidgetLine>,
    },
    #[serde(rename_all = "camelCase")]
    Notify {
        text: String,
        level: String,
    },
    #[serde(rename_all = "camelCase")]
    UnrestoreEditor {
        text: String,
    },
    #[serde(rename_all = "camelCase")]
    AdoptAsWorker {
        name: String,
        tools: Vec<ToolDef>,
        done_flag: bool,
    },
    #[serde(rename_all = "camelCase")]
    QueryState {
        #[serde(skip_serializing_if = "Option::is_none")]
        since: Option<u64>,
    },
    RefreshModels,
}
