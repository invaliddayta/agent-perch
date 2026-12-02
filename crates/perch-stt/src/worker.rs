//! `perch stt-worker` launcher: validates `PERCH_STT_MODEL` and execs the sibling
//! `perch-stt-worker` sidecar (or `PERCH_STT_WORKER` override).
//!
//! If the model or sidecar is missing or the backend is unavailable, emits a single
//! `{"fatal": "..."}\n` line on stdout + clear stderr log and exits 1.

use serde_json::json;
use std::io::{self, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const REQUIRED_MODEL_FILES: [&str; 3] = [
    "encoder_fp16.safetensors",
    "decoder_joint_fp32.safetensors",
    "vocab.txt",
];

fn fatal(msg: &str) -> i32 {
    eprintln!("perch stt-worker: FATAL: {msg}");
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let _ = writeln!(out, "{}", json!({ "fatal": msg }));
    let _ = out.flush();
    1
}

/// Check that `model_dir` contains the packed Fluid Speech Pro GPU model files.
pub fn validate_model_dir(model_dir: &str) -> Result<(), String> {
    if model_dir.is_empty() {
        return Err("no speech model in (PERCH_STT_MODEL not set): run scripts/prepare-stt.sh".into());
    }
    let dir = Path::new(model_dir);
    let missing: Vec<&str> = REQUIRED_MODEL_FILES
        .iter()
        .copied()
        .filter(|f| !dir.join(f).is_file())
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "no speech model in {model_dir} (missing {}): run scripts/prepare-stt.sh",
            missing.join(", ")
        ));
    }
    Ok(())
}

/// Locate the Nix-packaged `perch-stt-worker` binary (`PERCH_STT_WORKER` override or sibling of `perch`).
pub fn resolve_worker_bin() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("PERCH_STT_WORKER") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("perch-stt-worker");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    None
}

/// Run `perch stt-worker [args...]` by exec'ing `perch-stt-worker`.
pub fn run_stt_worker(args: &[String]) -> i32 {
    let is_probe = args.iter().any(|a| a == "--health-check" || a == "--warmup");
    if !is_probe {
        let model_dir = std::env::var("PERCH_STT_MODEL").unwrap_or_default();
        if let Err(msg) = validate_model_dir(&model_dir) {
            return fatal(&msg);
        }
    }
    let Some(worker) = resolve_worker_bin() else {
        return fatal(
            "GPU speech recognizer (perch-stt-worker) not installed alongside perch (no CPU fallback)",
        );
    };
    let err = Command::new(&worker).args(args).exec();
    fatal(&format!("failed to exec {}: {err}", worker.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn validate_model_dir_checks_required_gpu_files() {
        assert_eq!(
            validate_model_dir("").unwrap_err(),
            "no speech model in (PERCH_STT_MODEL not set): run scripts/prepare-stt.sh"
        );
        let dir = tempdir().unwrap();
        let s = dir.path().to_string_lossy().into_owned();
        let err = validate_model_dir(&s).unwrap_err();
        assert!(err.contains("encoder_fp16.safetensors") && err.contains("prepare-stt"), "{err}");
        for f in REQUIRED_MODEL_FILES {
            fs::write(dir.path().join(f), b"stub").unwrap();
        }
        assert!(validate_model_dir(&s).is_ok());
    }
}
