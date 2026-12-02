//! $PERCH_HOME path layout (100% compatible with live ~/.perch).

use perch_types::BOSS;
use std::path::PathBuf;

pub fn user_home() -> PathBuf {
    env_dir("HOME").unwrap_or_else(|| PathBuf::from("/root"))
}

fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from)
}

pub fn home() -> PathBuf {
    env_dir("PERCH_HOME").unwrap_or_else(|| user_home().join(".perch"))
}

pub fn pi_dir() -> PathBuf {
    env_dir("PI_CODING_AGENT_DIR").unwrap_or_else(|| user_home().join(".pi").join("agent"))
}

pub fn expand_home(dir: &str) -> PathBuf {
    if dir == "~" {
        user_home()
    } else if let Some(rest) = dir.strip_prefix("~/") {
        user_home().join(rest)
    } else {
        PathBuf::from(dir)
    }
}

/// `~/data/<live>` for the default `~/.perch`, else `$PERCH_HOME/<name>` (isolated test homes).
fn data_dir(live: &str, name: &str) -> PathBuf {
    let canon = |p: PathBuf| std::fs::canonicalize(&p).unwrap_or(p);
    if canon(home()) == canon(user_home().join(".perch")) {
        user_home().join("data").join(live).join(name)
    } else {
        home().join(name)
    }
}

/// Telemetry archive root: `~/data/perch/telemetry` (live) or `$PERCH_HOME/telemetry`.
pub fn telemetry_dir() -> PathBuf {
    data_dir("perch", "telemetry")
}

/// Dictation corpus root: `~/data/voice/perch-dictation` (live) or `$PERCH_HOME/perch-dictation`.
pub fn dictation_dir() -> PathBuf {
    data_dir("voice", "perch-dictation")
}

#[derive(Debug, Clone)]
pub struct Paths {
    pub root: PathBuf,
}

impl Paths {
    pub fn from_env() -> Self {
        Self { root: home() }
    }

    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn settings(&self) -> PathBuf { self.root.join("settings.json") }
    pub fn install(&self) -> PathBuf { self.root.join("install.json") }
    pub fn guidance(&self) -> PathBuf { self.root.join("guidance.md") }
    pub fn rules(&self) -> PathBuf { self.root.join("RULES.md") }
    pub fn models(&self) -> PathBuf { self.root.join("models.json") }
    pub fn chat(&self) -> PathBuf { self.root.join("chat.jsonl") }
    pub fn questions(&self) -> PathBuf { self.root.join("questions") }
    pub fn question(&self, id: &str) -> PathBuf { self.questions().join(format!("{id}.json")) }
    pub fn media_dir(&self) -> PathBuf { self.root.join("media") }
    pub fn media(&self, name: &str) -> PathBuf { self.media_dir().join(name) }
    pub fn files_dir(&self) -> PathBuf { self.root.join("files") }
    pub fn upload_archive(&self) -> PathBuf { self.root.join("archive") }
    pub fn file(&self, name: &str) -> PathBuf { self.files_dir().join(name) }
    pub fn agents(&self) -> PathBuf { self.root.join("agents") }
    pub fn agent(&self, name: &str) -> PathBuf { self.agents().join(name) }
    pub fn status(&self, name: &str) -> PathBuf { self.agent(name).join("status.json") }
    pub fn events(&self, name: &str) -> PathBuf { self.agent(name).join("events.jsonl") }
    pub fn brief(&self, name: &str) -> PathBuf { self.agent(name).join("brief.md") }
    pub fn run_script(&self, name: &str) -> PathBuf { self.agent(name).join("run.sh") }
    pub fn exit_info(&self, name: &str) -> PathBuf { self.agent(name).join("exit.json") }
    pub fn end_intent(&self, name: &str) -> PathBuf { self.agent(name).join("end.json") }
    pub fn scopes(&self, name: &str) -> PathBuf { self.agent(name).join("scopes") }
    pub fn session_dir(&self, name: &str) -> PathBuf { self.agent(name).join("session") }
    pub fn inbox(&self, name: &str) -> PathBuf { self.agent(name).join("inbox") }
    pub fn inbox_log(&self, name: &str) -> PathBuf { self.agent(name).join("inbox.log") }
    pub fn picked(&self, name: &str) -> PathBuf { self.agent(name).join("picked") }
    pub fn late(&self) -> PathBuf { self.agent(BOSS).join("late.json") }
    pub fn present(&self) -> PathBuf { self.root.join("present") }
    pub fn presence(&self, pid: u32) -> PathBuf { self.present().join(format!("{pid}.json")) }
    pub fn adopt_dir(&self) -> PathBuf { self.root.join("adopt") }
    pub fn adopt(&self, pid: u32) -> PathBuf { self.adopt_dir().join(format!("{pid}.json")) }
    pub fn agent_node(&self, name: &str) -> PathBuf { self.agent(name).join("node.json") }
    pub fn nodes_file(&self) -> PathBuf { self.root.join("nodes.json") }
    pub fn node_dir(&self) -> PathBuf { self.root.join("node") }
    pub fn node_live_dir(&self) -> PathBuf { self.root.join("nodes") }
    pub fn node_live(&self, node: &str) -> PathBuf { self.node_live_dir().join(format!("{node}.json")) }
    pub fn reviews(&self) -> PathBuf { self.root.join("reviews") }
    pub fn review_feedback(&self) -> PathBuf { self.root.join("review-feedback") }
    pub fn approvals(&self) -> PathBuf { self.root.join("approvals") }
    pub fn vault(&self) -> PathBuf { self.root.join("vault") }
    pub fn leases_revoked(&self) -> PathBuf { self.root.join("leases-revoked.json") }
    pub fn notify_log(&self) -> PathBuf { self.root.join("notify.jsonl") }
    pub fn apps(&self) -> PathBuf { self.root.join("apps.json") }
    pub fn app_installs(&self) -> PathBuf { self.root.join("app-installs.jsonl") }
    pub fn app_dist(&self) -> PathBuf { self.root.join("app-dist") }
    pub fn recoveries(&self) -> PathBuf { self.root.join("recoveries") }
    pub fn resources(&self) -> PathBuf { self.root.join("resources.json") }
    pub fn health_dir(&self) -> PathBuf { self.root.join("health") }
    pub fn health(&self, name: &str) -> PathBuf { self.health_dir().join(format!("{name}.json")) }
    pub fn spend_index(&self) -> PathBuf { self.root.join("spend-index.json") }
    pub fn stall_dir(&self) -> PathBuf { self.root.join("stall") }
    pub fn stall_state(&self, name: &str) -> PathBuf { self.stall_dir().join(format!("{name}.json")) }
    pub fn tls(&self) -> PathBuf { self.root.join("tls") }
    pub fn models_dir(&self) -> PathBuf { self.root.join("models") }
    pub fn sandboxes(&self) -> PathBuf { self.root.join("sandboxes.json") }
    pub fn schedule(&self) -> PathBuf { self.root.join("schedule.json") }
    pub fn schedule_lock(&self) -> PathBuf { self.root.join("schedule.lock") }
    pub fn schedule_log(&self) -> PathBuf { self.root.join("schedule-log.jsonl") }
    pub fn schedule_ops_dir(&self) -> PathBuf { self.root.join("schedule-ops") }
    pub fn schedule_mirror(&self) -> PathBuf { self.root.join("schedule-mirror.json") }
}
