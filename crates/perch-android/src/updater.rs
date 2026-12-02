//! Silent self-updates from the perch server (`Updater.java`): `/app/version`, `/app/perch.apk`.
//! Checked when the app comes to the front and at most hourly from the push link; installed when
//! the user leaves the app (an update ends the process) or at once when asked. The APK is
//! streamed to the cache dir while hashing and must match version.json's SHA-256; only then the
//! shim hands the file to a PackageInstaller session. Every step goes to perch's install log.

use crate::engine::{Engine, lock};
use crate::notify;
use crate::util::{get_long, hex, opt_str};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

pub const EVERY_MS: i64 = 3_600_000;
/// The update notification's id (the push service's own is 1).
pub const NOTE: i64 = 2;
/// An APK larger than this is refused (the app is a few MB).
pub const MAX_APK: u64 = 256 << 20;
pub const APK_FILE: &str = "perch-update.apk";

/// What a fresh version.json means for this build.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    UpToDate,
    Wait,
    Install,
}

pub fn decide(latest: i64, installed: i64, in_front: bool, even_in_front: bool) -> Decision {
    if latest <= installed {
        Decision::UpToDate
    } else if in_front && !even_in_front {
        Decision::Wait
    } else {
        Decision::Install
    }
}

/// Copies `r` to `path` (0600) while hashing; the file is removed unless its SHA-256 (hex)
/// matches `want`. Returns the size.
pub fn download_verified(r: &mut dyn Read, path: &Path, want: &str) -> Result<u64, String> {
    let res = (|| -> Result<u64, String> {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let mut f = o.open(path).map_err(|e| e.to_string())?;
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 65536];
        let mut n = 0u64;
        loop {
            let k = r.read(&mut buf).map_err(|e| e.to_string())?;
            if k == 0 {
                break;
            }
            n += k as u64;
            if n > MAX_APK {
                return Err("the APK is too large".into());
            }
            h.update(&buf[..k]);
            f.write_all(&buf[..k]).map_err(|e| e.to_string())?;
        }
        f.sync_all().map_err(|e| e.to_string())?;
        if hex(&h.finalize()) != want {
            return Err("checksum mismatch".into());
        }
        Ok(n)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(path);
    }
    res
}

impl Engine {
    pub fn apk_path(&self) -> PathBuf {
        self.cfg.cache_dir.join(APK_FILE)
    }

    /// Check (at most hourly unless `now`) and install a newer build, on its own thread.
    pub fn update_check(self: &Arc<Self>, now: bool, even_in_front: bool) {
        let last = lock(&self.prefs).d.update_check;
        if !now && self.now() - last < EVERY_MS {
            return;
        }
        if self.update_running.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("perch-update".into())
            .spawn(move || {
                if let Err(e) = me.update_once(even_in_front) {
                    me.log(&format!("update: {e}"));
                    *lock(&me.update) = format!("update failed: {e}");
                }
                me.update_running.store(false, Ordering::SeqCst);
            });
        if spawned.is_err() {
            self.update_running.store(false, Ordering::SeqCst);
        }
    }

    /// One check, on the caller's thread (tests call it directly).
    pub fn update_once(self: &Arc<Self>, even_in_front: bool) -> Result<(), String> {
        let v: Value = serde_json::from_slice(
            &self
                .get_raw("app/version")?
                .bytes(1 << 20)
                .map_err(|e| e.msg)?,
        )
        .map_err(|e| e.to_string())?;
        {
            let mut p = lock(&self.prefs);
            p.d.update_check = self.now();
            let _ = p.save();
        }
        let in_front = self.in_front.load(Ordering::SeqCst) > 0;
        match decide(
            get_long(&v, "versionCode")?,
            self.cfg.version_code,
            in_front,
            even_in_front,
        ) {
            Decision::UpToDate => {
                *lock(&self.update) = format!("up to date ({})", self.cfg.version_name)
            }
            Decision::Wait => {
                *lock(&self.update) = format!(
                    "update {} installs when you leave the app",
                    opt_str(&v, "versionName", "")
                )
            }
            Decision::Install => self.install(&v, if even_in_front { "button" } else { "auto" })?,
        }
        Ok(())
    }

    fn install(self: &Arc<Self>, v: &Value, how: &str) -> Result<(), String> {
        let to = opt_str(v, "versionName", "");
        {
            let mut p = lock(&self.prefs);
            p.d.update_to = to.clone();
            p.d.update_how = how.to_string();
            p.save().map_err(|e| e.to_string())?; // the install ends this process
        }
        let can = self
            .host
            .call("canInstall", &json!({}))
            .get("ok")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !can {
            // Once: the user lets perch install (its own) updates.
            self.host.call(
                "note",
                &json!({"id": NOTE, "channel": notify::updates_channel(), "title": "Allow perch to update itself",
                        "text": "Tap, then turn on “Allow from this source” (once)", "tap": "unknown-sources"}),
            );
            *lock(&self.update) = format!("update {to} waits for “Install unknown apps”");
            self.report("no-permission", &to, how, "Install unknown apps is off");
            return Ok(());
        }
        let mut resp = self.get_raw("app/perch.apk")?;
        let path = self.apk_path();
        let size = download_verified(resp.reader(), &path, &opt_str(v, "sha256", ""))?;
        let r = self.host.call(
            "install",
            &json!({"path": path.to_string_lossy(), "size": size}),
        );
        if let Some(e) = r.get("error").and_then(Value::as_str) {
            let _ = std::fs::remove_file(&path);
            return Err(e.to_string());
        }
        *lock(&self.update) = format!("installing {to}…");
        self.report("committed", &to, how, "");
        Ok(())
    }

    /// One step of an update, to perch's install log (`api/app/install`). Best effort.
    pub fn report(self: &Arc<Self>, step: &str, to: &str, how: &str, msg: &str) {
        let body = json!({"device": self.cfg.device, "step": step, "code": self.cfg.version_code,
                          "version": self.cfg.version_name, "to": to, "how": how, "msg": msg});
        self.post_later("api/app/install".into(), body, "report");
    }

    /// After an update: the new build reports itself once ("running", with the build before).
    pub fn report_running(self: &Arc<Self>) {
        let (was, how) = {
            let mut p = lock(&self.prefs);
            let was = p.d.reported_code;
            if was == self.cfg.version_code {
                return;
            }
            p.d.reported_code = self.cfg.version_code;
            let _ = p.save();
            (was, p.d.update_how.clone())
        };
        let msg = if was == 0 {
            "first start".to_string()
        } else {
            format!("was {was}")
        };
        let name = self.cfg.version_name.clone();
        self.report("running", &name, &how, &msg);
    }

    /// The installer's answer (`Updater.Result`): status -1 = pending user action, 0 = success.
    /// Returns what the shim does: `{action: "confirm" | "note" | "cancelNote"}`.
    pub fn install_result(
        self: &Arc<Self>,
        status: i64,
        message: &str,
        has_confirm: bool,
    ) -> Value {
        let _ = std::fs::remove_file(self.apk_path());
        let (to, how) = {
            let p = lock(&self.prefs);
            (p.d.update_to.clone(), p.d.update_how.clone())
        };
        let step = match status {
            -1 => "user-action",
            0 => "installed",
            _ => "failed",
        };
        let msg = if status == 0 || status == -1 {
            String::new()
        } else {
            format!("{status}: {message}")
        };
        self.report(step, &to, &how, &msg);
        match status {
            -1 => {
                if !has_confirm {
                    return json!({});
                }
                *lock(&self.update) = "update waits for your confirmation".into();
                if self.visible.load(Ordering::SeqCst) {
                    json!({"action": "confirm"})
                } else {
                    json!({"action": "note", "id": NOTE, "channel": notify::updates_channel(),
                           "title": "perch update ready", "text": "Tap to install (confirm once)"})
                }
            }
            0 => json!({"action": "cancelNote", "id": NOTE}),
            _ => {
                *lock(&self.update) = format!("update not installed: {message}");
                json!({})
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decisions() {
        assert_eq!(decide(5, 5, false, false), Decision::UpToDate);
        assert_eq!(decide(4, 5, false, true), Decision::UpToDate);
        assert_eq!(decide(6, 5, true, false), Decision::Wait);
        assert_eq!(decide(6, 5, true, true), Decision::Install);
        assert_eq!(decide(6, 5, false, false), Decision::Install);
    }

    #[test]
    fn checksum() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(APK_FILE);
        let apk = b"PK\x03\x04 not really an apk".to_vec();
        let good = hex(&Sha256::digest(&apk));
        assert_eq!(
            download_verified(&mut &apk[..], &p, &good).unwrap(),
            apk.len() as u64
        );
        assert_eq!(std::fs::read(&p).unwrap(), apk);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let bad = "0".repeat(64);
        assert_eq!(
            download_verified(&mut &apk[..], &p, &bad).unwrap_err(),
            "checksum mismatch"
        );
        assert!(!p.exists(), "a file that fails the check is removed");
        assert_eq!(
            download_verified(&mut &apk[..], &p, "").unwrap_err(),
            "checksum mismatch"
        );
    }
}
