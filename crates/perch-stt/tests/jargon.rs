//! Unit and regression tests for the deterministic Tier 1+2 jargon normalizer:
//! - Generic developer & Perch jargon rules (Tier 1 unconditional + Tier 2 context-guarded).
//! - Word-boundary safety and custom user JSON extension (`~/.perch/stt-jargon.json`).
//! - Public FLEURS EN+DE regression (228 clips, 4,674 words): strictly 0 false positives.

use perch_stt::{normalize_jargon, JargonNormalizer};
use std::fs;
use tempfile::tempdir;

#[test]
fn jargon_default_cases() {
    let cases = [
        // --- Qwen (Tier 2, context-guarded) ---
        ("run gwen as the offline ASR teacher", "run Qwen as the offline ASR teacher"),
        ("compare gwen against whisper on dictation", "compare Qwen against whisper on dictation"),
        ("load the local gwen model on the gpu", "load the local Qwen model on the gpu"),
        ("benchmark Gwen fp16 inference speed", "benchmark Qwen fp16 inference speed"),
        ("check gwen token latency on this prompt", "check Qwen token latency on this prompt"),
        ("evaluate gwen versus fluid on audio eval", "evaluate Qwen versus fluid on audio eval"),
        ("quantize the gwen llm to gguf format", "quantize the Qwen llm to gguf format"),
        // --- Perch (Tier 2, context-guarded) ---
        ("open the purge dashboard on android", "open the Perch dashboard on android"),
        ("check the purge worker cards right now", "check the Perch worker cards right now"),
        ("test voice dictation in the Purge app", "test voice dictation in the Perch app"),
        ("restart the purge rust server after build", "restart the Perch rust server after build"),
        ("send the brief to the purge boss session", "send the brief to the Perch boss session"),
        ("inspect purge notifications on the phone", "inspect Perch notifications on the phone"),
        // --- tinygrad (Tier 1) ---
        ("profile the tiny grad kernel cache", "profile the tinygrad kernel cache"),
        ("update Tiny Grad to the latest commit", "update tinygrad to the latest commit"),
        ("compile the encoder with tiny-grad", "compile the encoder with tinygrad"),
        ("check tiny grad opencl device selection", "check tinygrad opencl device selection"),
        ("tiny grad ran the matmul cleanly", "tinygrad ran the matmul cleanly"),
        ("debug the Tiny-Grad runtime error", "debug the tinygrad runtime error"),
        // --- xhigh (Tier 1) ---
        ("run that model with xhi reasoning", "run that model with xhigh reasoning"),
        ("switch effort level from medium to Xhi", "switch effort level from medium to xhigh"),
        ("XHI took longer but found the bug", "xhigh took longer but found the bug"),
        // --- subagent (Tier 1) ---
        ("delegate that check to a sub agent", "delegate that check to a subagent"),
        ("wait for the Sub-Agent to finish", "wait for the subagent to finish"),
        ("each sub agent gets its own directory", "each subagent gets its own directory"),
        // --- Tailscale (Tier 1) ---
        ("check the tail scale status on laptop", "check the Tailscale status on laptop"),
        ("connect over Tail-Scale before pushing", "connect over Tailscale before pushing"),
        // --- KeePass (Tier 1) ---
        ("unlock the key pass vault for deployment", "unlock the KeePass vault for deployment"),
        ("rotate the secret stored in keypass", "rotate the secret stored in KeePass"),
        // --- VRAM (Tier 1) ---
        ("check peak v ram usage during inference", "check peak VRAM usage during inference"),
    ];

    for (i, (input, expected)) in cases.iter().enumerate() {
        assert_eq!(
            normalize_jargon(input),
            *expected,
            "case #{i} failed for input {input:?}"
        );
    }
}

#[test]
fn jargon_tier1_extended_rules_and_boundaries() {
    let cases = [
        ("launch two sub agents in parallel", "launch two subagents in parallel"),
        ("check the tail net routes", "check the tailnet routes"),
        ("isolate each git work tree", "isolate each git worktree"),
        ("clean up stale work-trees", "clean up stale worktrees"),
        ("export weights to safe tensors", "export weights to safetensors"),
        ("append rows to json l", "append rows to JSONL"),
        ("attach to the t mux session", "attach to the tmux session"),
        ("run inside b wrap sandbox", "run inside bwrap sandbox"),
        ("quantize to g guf", "quantize to GGUF"),
        ("key-pass and keypass both match", "KeePass and KeePass both match"),
        ("already spelled xhigh and tinygrad", "already spelled xhigh and tinygrad"),
        ("empty string stays empty", "empty string stays empty"),
    ];
    for (input, expected) in cases {
        assert_eq!(normalize_jargon(input), expected, "input={input:?}");
    }
    assert_eq!(normalize_jargon(""), "");
}

#[test]
fn jargon_tier2_context_guards_and_tier1_chaining() {
    // Unrelated English uses of Gwen / purge MUST NOT be rewritten.
    let unchanged = [
        "tell Gwen we are meeting at seven for dinner",
        "please purge the old temporary files from disk",
        "purge the browser cache and reload the page",
    ];
    for text in unchanged {
        assert_eq!(
            normalize_jargon(text),
            text,
            "Tier 2 false positive on {text:?}"
        );
    }

    // Tier 1 runs before Tier 2, so Tier 1 outputs can supply Tier 2 context anchors.
    assert_eq!(
        normalize_jargon("benchmark gwen in v ram"),
        "benchmark Qwen in VRAM"
    );
    assert_eq!(
        normalize_jargon("quantize gwen to g guf"),
        "quantize Qwen to GGUF"
    );
}

#[test]
fn jargon_custom_json_and_user_overlay() {
    let custom = JargonNormalizer::from_json(
        r#"{
            "tier1": [{ "pattern": "\\bfoo[\\s-]+bar\\b", "replacement": "FooBar$1" }],
            "tier2": [{ "pattern": "\\bbaz\\b", "replacement": "BAZ", "context": ["widget"] }]
        }"#,
    )
    .unwrap();
    // NoExpand ensures literal `$1` is preserved without regex capture expansion.
    assert_eq!(custom.normalize("check foo bar"), "check FooBar$1");
    assert_eq!(custom.normalize("check baz"), "check baz");
    assert_eq!(custom.normalize("check baz widget"), "check BAZ widget");

    let tmp = tempdir().unwrap();
    let overlay = tmp.path().join("stt-jargon.json");
    fs::write(
        &overlay,
        r#"{"tier1":[{"pattern":"\\bmy[\\s-]+host\\b","replacement":"myhost"}]}"#,
    )
    .unwrap();
    let merged = JargonNormalizer::from_defaults_with_user_file(&overlay);
    assert_eq!(merged.normalize("deploy to my host via t mux"), "deploy to myhost via tmux");

    assert!(JargonNormalizer::from_json("not json").is_err());
    assert!(JargonNormalizer::from_json(r#"{"tier1":[{"pattern":"[unclosed","replacement":"x"}]}"#).is_err());
    assert!(JargonNormalizer::from_json(r#"{"tier2":[{"pattern":"\\ba\\b","replacement":"A","context":[]}]}"#).is_err());
}

#[test]
fn jargon_fleurs_zero_false_positives() {
    let fixture = include_str!("fixtures/fleurs_en_de.txt");
    let lines: Vec<&str> = fixture.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 228, "expected all 228 public FLEURS EN+DE clips");

    let mut changed = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let out = normalize_jargon(line);
        if out != *line {
            changed.push((idx, *line, out));
        }
    }
    assert!(
        changed.is_empty(),
        "expected 0 false positives on 228 public FLEURS clips, got {}: {:?}",
        changed.len(),
        changed
    );
}
