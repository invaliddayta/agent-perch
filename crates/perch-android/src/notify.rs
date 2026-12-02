//! perch's push events as Android notifications (`Notifier.java`): which channel, which texts,
//! which intents and request codes. The shim only builds the `Notification` from this spec.

use crate::util::{java_hash, opt_long, opt_str};
use perch_types::NotifyKind;
use serde_json::{Value, json};

pub const CH_SERVICE: &str = "service";
pub const CH_QUESTIONS: &str = "questions";
pub const CH_APPROVALS: &str = "approvals";
pub const CH_BOSS: &str = "boss";
pub const CH_WORKERS: &str = "workers";
pub const CH_UPDATES: &str = "updates";

/// The notification channels, created once by the push service.
pub fn channels() -> Value {
    json!([
        {"id": CH_SERVICE, "name": "Connection", "importance": "min",
         "description": "The permanent notification that keeps the link to perch alive", "badge": false},
        {"id": CH_QUESTIONS, "name": "Questions for you", "importance": "high",
         "description": "The boss asks you something (and later: approvals)", "badge": true},
        {"id": CH_APPROVALS, "name": "Approval requests", "importance": "high",
         "description": "An agent asks for a password: approve with your fingerprint", "badge": true},
        {"id": CH_BOSS, "name": "Boss messages", "importance": "default",
         "description": "The boss tells you something in the chat", "badge": true},
        {"id": CH_WORKERS, "name": "Workers", "importance": "default",
         "description": "A worker finished or died", "badge": true},
    ])
}

/// The updates channel (created when an update note is first shown).
pub fn updates_channel() -> Value {
    json!({"id": CH_UPDATES, "name": "App updates", "importance": "default", "description": "", "badge": true})
}

/// The text of the push service's own (ongoing) notification.
pub fn status_text(link: &str) -> String {
    format!("{link} · tap for settings")
}

/// The push service's own notification: texts and its three actions.
pub fn status_spec(link: &str) -> Value {
    json!({"title": "perch", "text": status_text(link), "open": "Open perch", "approvals": "Approvals", "settings": "Settings",
           "approvalsLink": "/#/approvals"})
}

/// What to do with one `notify` event: `{"cancel": tag}` for a closed one, else the notification.
pub fn spec(e: &Value, now: i64) -> Value {
    let kind_s = opt_str(e, "kind", "");
    let tag = opt_str(e, "tag", "x");
    let kind: Option<NotifyKind> = serde_json::from_value(Value::String(kind_s.clone())).ok();
    if kind == Some(NotifyKind::Closed) {
        return json!({"cancel": tag});
    }
    let (channel, label) = match kind {
        Some(NotifyKind::Question) => (CH_QUESTIONS, "A question for you"),
        Some(NotifyKind::Approval) => (CH_APPROVALS, "An approval request"),
        Some(NotifyKind::Boss) => (CH_BOSS, "A message from the boss"),
        Some(NotifyKind::Dead) => (CH_WORKERS, "A worker died"),
        _ => (CH_WORKERS, "A worker finished"),
    };
    let approval = kind == Some(NotifyKind::Approval);
    let approve = match tag.strip_prefix("a:") {
        Some(id) if approval => json!({
            "id": id,
            "data": format!("perch://approve/{id}"),
            "denyData": format!("perch://deny/{id}"),
            "okCode": java_hash(&format!("ok{id}")),
            "noCode": java_hash(&format!("no{id}")),
            "ok": "Approve",
            "no": "Deny",
            "link": "/#/approvals",
        }),
        _ => Value::Null,
    };
    let message = matches!(
        kind,
        Some(NotifyKind::Question) | Some(NotifyKind::Approval)
    );
    json!({
        "tag": tag,
        "channel": channel,
        // On the lock screen only the kind shows; the text after unlocking.
        "publicTitle": "perch",
        "publicText": label,
        "title": opt_str(e, "title", "perch"),
        "body": opt_str(e, "body", ""),
        "group": kind_s,
        "data": format!("perch://open/{tag}"), // distinct intents per notification
        "link": if approval { "/#/approvals".to_string() } else { opt_str(e, "link", "") },
        "requestCode": java_hash(&tag),
        "when": opt_long(e, "at", now),
        "category": if message { "msg" } else { "status" },
        "approve": approve,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_channels_and_intents() {
        let s = spec(
            &json!({"kind": "approval", "tag": "a:kp-9", "title": "T", "body": "B", "at": 5, "link": "approvals"}),
            1,
        );
        assert_eq!(s["channel"], CH_APPROVALS);
        assert_eq!(s["link"], "/#/approvals");
        assert_eq!(s["approve"]["id"], "kp-9");
        assert_eq!(s["approve"]["okCode"], java_hash("okkp-9"));
        assert_eq!(s["category"], "msg");
        assert_eq!(s["when"], 5);
        assert_eq!(s["requestCode"], java_hash("a:kp-9"));

        let s = spec(
            &json!({"kind": "finished", "tag": "w:x", "link": "/#/overview"}),
            77,
        );
        assert_eq!(
            (s["channel"].as_str(), s["publicText"].as_str()),
            (Some(CH_WORKERS), Some("A worker finished"))
        );
        assert_eq!(
            (s["title"].as_str(), s["when"].as_i64(), s["link"].as_str()),
            (Some("perch"), Some(77), Some("/#/overview"))
        );
        assert!(s["approve"].is_null());
        assert_eq!(s["category"], "status");

        assert_eq!(
            spec(&json!({"kind": "dead"}), 0)["publicText"],
            "A worker died"
        );
        assert_eq!(spec(&json!({"kind": "something-new"}), 0)["tag"], "x");
        assert_eq!(
            spec(&json!({"kind": "closed", "tag": "q:1"}), 0),
            json!({"cancel": "q:1"})
        );
        assert_eq!(
            spec(&json!({"kind": "question", "tag": "q:1"}), 0)["channel"],
            CH_QUESTIONS
        );
        assert_eq!(
            spec(&json!({"kind": "boss", "tag": "chat:1"}), 0)["channel"],
            CH_BOSS
        );
        // an approval tag without "a:" gets no actions
        assert!(spec(&json!({"kind": "approval", "tag": "zz"}), 0)["approve"].is_null());
        assert_eq!(channels().as_array().unwrap().len(), 5);
        assert_eq!(status_text("connecting"), "connecting · tap for settings");
    }
}
