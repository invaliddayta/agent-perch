//! Defensive parsers for provider-reported subscription quota payloads.

use chrono::DateTime;
use perch_types::{Subscription, UsageDetail, UsageWindow};
use serde_json::{Map, Value};

/// Parsed subscription fields prior to attaching `status`, `at`, and `error`.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedUsage {
    pub id: String,
    pub name: String,
    pub plan: Option<String>,
    pub five_hour: Option<UsageWindow>,
    pub week: Option<UsageWindow>,
    pub allowance: Option<UsageWindow>,
    pub limit_reached: Option<bool>,
    pub details: Vec<UsageDetail>,
}

impl ParsedUsage {
    pub fn empty(id: &str, name: &str) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            plan: None,
            five_hour: None,
            week: None,
            allowance: None,
            limit_reached: None,
            details: Vec::new(),
        }
    }

    pub fn has_any_reading(&self) -> bool {
        self.five_hour.as_ref().and_then(|w| w.percent).is_some()
            || self.week.as_ref().and_then(|w| w.percent).is_some()
            || self.allowance.as_ref().and_then(|w| w.percent).is_some()
    }

    pub fn to_subscription(
        &self,
        status: &str,
        at: Option<u64>,
        error: Option<String>,
    ) -> Subscription {
        Subscription {
            id: self.id.clone(),
            name: self.name.clone(),
            plan: self.plan.clone(),
            status: status.to_string(),
            error,
            at,
            five_hour: self.five_hour.clone(),
            week: self.week.clone(),
            allowance: self.allowance.clone(),
            limit_reached: self.limit_reached,
            details: self.details.clone(),
        }
    }
}

fn num(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    match v {
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite()),
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                Some(0.0)
            } else {
                t.parse::<f64>().ok().filter(|x| x.is_finite())
            }
        }
        _ => None,
    }
}

fn clean_zero(n: f64) -> f64 {
    if n == 0.0 { 0.0 } else { n }
}

fn pct(v: Option<&Value>) -> Option<f64> {
    let n = num(v)?;
    let rounded = ((n * 10.0).round() / 10.0).clamp(0.0, 100.0);
    Some(clean_zero(rounded))
}

fn fmt_num(n: f64) -> String {
    format!("{}", clean_zero(n))
}

fn fmt_en_us_int(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + usize::from(neg));
    if neg {
        out.push('-');
    }
    let len = digits.len();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn parse_time_ms(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    if let Value::String(s) = v {
        if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
            let ms = dt.timestamp_millis();
            return (ms >= 0).then_some(ms as u64);
        }
        if let Ok(dt) = DateTime::parse_from_rfc2822(s) {
            let ms = dt.timestamp_millis();
            return (ms >= 0).then_some(ms as u64);
        }
        return None;
    }
    let n = num(Some(v))?;
    let ms = if n < 1e12 { n * 1000.0 } else { n };
    if ms.is_finite() && ms >= 0.0 {
        Some(ms.round() as u64)
    } else {
        None
    }
}

fn obj(v: Option<&Value>) -> Option<&Map<String, Value>> {
    v.and_then(Value::as_object)
}

fn title(s: &str) -> String {
    let replaced = perch_core::re!(r"[_-]+")
        .replace_all(s, " ");
    let mut chars = replaced.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
    }
}

/// Source must report a timestamp with a zone; a date alone isn't a reset time.
pub fn reset_timestamp(v: Option<&Value>) -> Option<u64> {
    let s = v?.as_str()?;
    if !perch_core::re!(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$").is_match(s) {
        return None;
    }
    if s.as_bytes().get(11..14) == Some(b"24:") {
        return None;
    }
    let dt = DateTime::parse_from_rfc3339(s).ok()?;
    let ms = dt.timestamp_millis();
    if ms > 0 {
        Some(ms as u64)
    } else {
        None
    }
}

/// Claude: GET `api.anthropic.com/api/oauth/usage`
pub fn parse_claude(j: &Value) -> ParsedUsage {
    let empty = Map::new();
    let d = j.as_object().unwrap_or(&empty);
    let win = |w: Option<&Value>| -> Option<UsageWindow> {
        let o = obj(w)?;
        Some(UsageWindow {
            percent: pct(o.get("utilization")),
            resets_at: parse_time_ms(o.get("resets_at")),
        })
    };

    let mut details = Vec::new();
    for (k, label) in [
        ("seven_day_opus", "Opus, week"),
        ("seven_day_sonnet", "Sonnet, week"),
    ] {
        if let Some(w) = win(d.get(k))
            && let Some(p) = w.percent {
                details.push(UsageDetail {
                    label: label.to_string(),
                    value: format!("{}%", fmt_num(p)),
                    percent: Some(p),
                    resets_at: w.resets_at,
                });
            }
    }

    let mut limit_reached = false;
    if let Some(arr) = d.get("limits").and_then(Value::as_array) {
        for item in arr {
            let Some(l) = item.as_object() else {
                continue;
            };
            let p = pct(l.get("percent"));
            let is_active = l.get("is_active").and_then(Value::as_bool) == Some(true);
            let is_critical = l.get("severity").and_then(Value::as_str) == Some("critical");
            if is_active && (p.unwrap_or(0.0) >= 100.0 || is_critical) {
                limit_reached = true;
            }
            let Some(scope) = obj(l.get("scope")) else {
                continue;
            };
            let what = obj(scope.get("model"))
                .and_then(|m| m.get("display_name"))
                .and_then(Value::as_str)
                .or_else(|| {
                    obj(scope.get("surface"))
                        .and_then(|s| s.get("display_name"))
                        .and_then(Value::as_str)
                });
            let Some(what) = what else {
                continue;
            };
            let group = l
                .get("group")
                .and_then(Value::as_str)
                .or_else(|| l.get("kind").and_then(Value::as_str))
                .unwrap_or("");
            let suffix = if group.contains("week") {
                ", week"
            } else if ["five", "hour", "session"].iter().any(|k| group.contains(k)) {
                ", 5 h"
            } else {
                ""
            };
            details.push(UsageDetail {
                label: format!("{what}{suffix}"),
                value: p
                    .map(|v| format!("{}%", fmt_num(v)))
                    .unwrap_or_else(|| "–".to_string()),
                percent: p,
                resets_at: parse_time_ms(l.get("resets_at")),
            });
        }
    }

    if let Some(extra) = obj(d.get("extra_usage")) {
        let on = extra.get("is_enabled").and_then(Value::as_bool) == Some(true);
        let used = num(extra.get("used_credits"));
        let max = num(extra.get("monthly_limit"));
        let value = if on {
            match (used, max) {
                (Some(u), Some(m)) if m != 0.0 => {
                    let cur = extra
                        .get("currency")
                        .and_then(Value::as_str)
                        .map(|c| format!(" {c}"))
                        .unwrap_or_default();
                    format!("{} of {}{cur}", fmt_num(u), fmt_num(m))
                }
                _ => "on".to_string(),
            }
        } else {
            "off".to_string()
        };
        details.push(UsageDetail {
            label: "Extra usage".to_string(),
            value,
            percent: None,
            resets_at: None,
        });
    }

    let five_hour = win(d.get("five_hour")).unwrap_or(UsageWindow {
        percent: None,
        resets_at: None,
    });
    let week = win(d.get("seven_day")).unwrap_or(UsageWindow {
        percent: None,
        resets_at: None,
    });
    if five_hour.percent.unwrap_or(0.0) >= 100.0 || week.percent.unwrap_or(0.0) >= 100.0 {
        limit_reached = true;
    }

    ParsedUsage {
        id: "claude".to_string(),
        name: "Claude".to_string(),
        plan: None,
        five_hour: Some(five_hour),
        week: Some(week),
        allowance: None,
        limit_reached: Some(limit_reached),
        details,
    }
}

/// ChatGPT / Codex: GET `chatgpt.com/backend-api/wham/usage` (with injectable `now_ms`).
pub fn parse_chatgpt_at(j: &Value, now: u64) -> ParsedUsage {
    let empty = Map::new();
    let d = j.as_object().unwrap_or(&empty);
    let rl = obj(d.get("rate_limit")).unwrap_or(&empty);
    let win = |w: Option<&Value>| -> UsageWindow {
        let Some(o) = obj(w) else {
            return UsageWindow {
                percent: None,
                resets_at: None,
            };
        };
        let after = num(o.get("reset_after_seconds"));
        let resets_at = parse_time_ms(o.get("reset_at")).or_else(|| {
            after.and_then(|s| {
                let target = (now as f64) + s * 1000.0;
                (target.is_finite() && target >= 0.0).then_some(target.round() as u64)
            })
        });
        UsageWindow {
            percent: pct(o.get("used_percent")),
            resets_at,
        }
    };

    let mut details = Vec::new();
    if let Some(credits) = obj(d.get("credits")) {
        let bal = num(credits.get("balance"));
        let unlimited = credits.get("unlimited").and_then(Value::as_bool) == Some(true);
        let value = if unlimited {
            "unlimited".to_string()
        } else if let Some(b) = bal {
            fmt_en_us_int(b.round() as i64)
        } else {
            "–".to_string()
        };
        details.push(UsageDetail {
            label: "Credits".to_string(),
            value,
            percent: None,
            resets_at: None,
        });
    }
    if let Some(review) = obj(d.get("code_review_rate_limit")) {
        let w = win(review.get("primary_window"));
        if let Some(p) = w.percent {
            details.push(UsageDetail {
                label: "Code review".to_string(),
                value: format!("{}%", fmt_num(p)),
                percent: Some(p),
                resets_at: w.resets_at,
            });
        }
    }

    let five_hour = win(rl.get("primary_window"));
    let week = win(rl.get("secondary_window"));
    let limit_reached = rl.get("limit_reached").and_then(Value::as_bool) == Some(true)
        || five_hour.percent.unwrap_or(0.0) >= 100.0
        || week.percent.unwrap_or(0.0) >= 100.0;
    let plan = d.get("plan_type").and_then(Value::as_str).map(title);

    ParsedUsage {
        id: "chatgpt".to_string(),
        name: "ChatGPT".to_string(),
        plan,
        five_hour: Some(five_hour),
        week: Some(week),
        allowance: None,
        limit_reached: Some(limit_reached),
        details,
    }
}

/// Mistral: GET `api.mistral.ai/v1/billing/budget`, only Vibe Code's included allowance.
pub fn parse_mistral(j: &Value) -> Result<ParsedUsage, String> {
    let err = || "no valid Vibe Code allowance and reset".to_string();
    let budget = obj(obj(Some(j)).and_then(|d| d.get("vibe_budget"))).ok_or_else(err)?;
    // Must be a JSON number (not string/null/NaN/Infinity), finite, in 0..=100.
    let percent = budget
        .get("usage_percentage")
        .and_then(Value::as_f64)
        .filter(|p| p.is_finite() && *p >= 0.0 && *p <= 100.0)
        .ok_or_else(err)?;
    let resets_at = reset_timestamp(budget.get("reset_at")).ok_or_else(err)?;
    Ok(ParsedUsage {
        id: "mistral".to_string(),
        name: "Mistral Vibe".to_string(),
        plan: None,
        five_hour: None,
        week: None,
        allowance: Some(UsageWindow {
            percent: Some(clean_zero(percent)),
            resets_at: Some(resets_at),
        }),
        limit_reached: Some(percent == 100.0),
        details: Vec::new(),
    })
}

