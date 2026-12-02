//! Deterministic, context-guarded post-normalization for technical/project STT jargon.
//!
//! Built-in defaults live in `crates/perch-stt/data/jargon.json`, and users can extend them
//! with `~/.perch/stt-jargon.json` (same JSON schema):
//! - **Tier 1**: unambiguous compound/misspelling rules applied unconditionally.
//! - **Tier 2**: homophones (`gwen -> Qwen`, `purge -> Perch`) applied only when
//!   a domain context anchor word is present in the same take (after Tier 1 runs).
//!
//! Callers in `perch-web` apply this only to returned partial/final transcript text; raw STT text
//! remains logged unnormalised in `perch-dictation/index.jsonl` for future model evaluation.

use regex::{NoExpand, Regex};
use serde::Deserialize;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

const DEFAULT_RULES_JSON: &str = include_str!("../data/jargon.json");

#[derive(Debug, Deserialize)]
struct RulesFile {
    #[serde(default)]
    tier1: Vec<Tier1RuleDef>,
    #[serde(default)]
    tier2: Vec<Tier2RuleDef>,
}

#[derive(Debug, Deserialize)]
struct Tier1RuleDef {
    pattern: String,
    replacement: String,
}

#[derive(Debug, Deserialize)]
struct Tier2RuleDef {
    pattern: String,
    replacement: String,
    context: Vec<String>,
}

struct Tier1Rule {
    regex: Regex,
    replacement: String,
}

struct Tier2Rule {
    regex: Regex,
    replacement: String,
    context: Regex,
}

/// Compiled deterministic Tier 1 + Tier 2 jargon normalizer.
pub struct JargonNormalizer {
    tier1: Vec<Tier1Rule>,
    tier2: Vec<Tier2Rule>,
}

impl JargonNormalizer {
    /// Compile rules from a JSON definition matching `data/jargon.json`.
    pub fn from_json(json: &str) -> Result<Self, String> {
        let parsed: RulesFile =
            serde_json::from_str(json).map_err(|e| format!("invalid jargon rules JSON: {e}"))?;

        let mut tier1 = Vec::with_capacity(parsed.tier1.len());
        for def in parsed.tier1 {
            let regex = compile_ci(&def.pattern)?;
            tier1.push(Tier1Rule {
                regex,
                replacement: def.replacement,
            });
        }

        let mut tier2 = Vec::with_capacity(parsed.tier2.len());
        for def in parsed.tier2 {
            if def.context.is_empty() {
                return Err(format!(
                    "tier2 rule for {:?} must specify at least one context word",
                    def.replacement
                ));
            }
            let regex = compile_ci(&def.pattern)?;
            let escaped: Vec<String> = def.context.iter().map(|w| regex::escape(w)).collect();
            let ctx_pat = format!(r"\b(?:{})\b", escaped.join("|"));
            let context = compile_ci(&ctx_pat)?;
            tier2.push(Tier2Rule {
                regex,
                replacement: def.replacement,
                context,
            });
        }

        Ok(Self { tier1, tier2 })
    }

    /// Compile rules from the bundled defaults plus an optional user JSON overlay file.
    pub fn from_defaults_with_user_file(path: &Path) -> Self {
        let mut base =
            Self::from_json(DEFAULT_RULES_JSON).expect("bundled data/jargon.json must be valid");
        if let Ok(raw) = fs::read_to_string(path)
            && let Ok(extra) = Self::from_json(&raw)
        {
            base.tier1.extend(extra.tier1);
            base.tier2.extend(extra.tier2);
        }
        base
    }

    /// Singleton compiled from bundled `crates/perch-stt/data/jargon.json` plus optional
    /// `$PERCH_HOME/stt-jargon.json`.
    pub fn default_normalizer() -> &'static Self {
        static INSTANCE: OnceLock<JargonNormalizer> = OnceLock::new();
        INSTANCE.get_or_init(|| {
            let user_file = perch_core::paths::home().join("stt-jargon.json");
            Self::from_defaults_with_user_file(&user_file)
        })
    }

    /// Apply Tier 1 rules followed by context-guarded Tier 2 rules.
    pub fn normalize(&self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let mut out = text.to_string();
        for rule in &self.tier1 {
            if rule.regex.is_match(&out) {
                out = rule
                    .regex
                    .replace_all(&out, NoExpand(&rule.replacement))
                    .into_owned();
            }
        }
        for rule in &self.tier2 {
            if rule.regex.is_match(&out) && rule.context.is_match(&out) {
                out = rule
                    .regex
                    .replace_all(&out, NoExpand(&rule.replacement))
                    .into_owned();
            }
        }
        out
    }
}

fn compile_ci(pattern: &str) -> Result<Regex, String> {
    Regex::new(&format!("(?i){pattern}"))
        .map_err(|e| format!("invalid jargon regex {pattern:?}: {e}"))
}

/// Normalize technical/project STT jargon using the bundled + optional user Tier 1+2 rules.
pub fn normalize_jargon(text: &str) -> String {
    JargonNormalizer::default_normalizer().normalize(text)
}
