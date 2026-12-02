//! What the app remembers, in a Rust-owned private file (`files/perch-prefs.json`, 0600, written
//! atomically) instead of SharedPreferences. On the first start after the update from the Java
//! app, the shim hands over its SharedPreferences "perch" once (`import_legacy`), so the laptop
//! key pin and the replay store survive the switch.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const FILE: &str = "perch-prefs.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Data {
    /// The user's server address as typed (None = the build's default).
    pub server: Option<String>,
    /// The last push event shown (-1 = none yet: a new install starts from now).
    pub last_event_id: i64,
    /// Request id -> until when it is remembered (ms): requests this phone answered.
    pub answered: BTreeMap<String, i64>,
    /// The trust authority's P-256 public key (SPKI, base64), pinned by the first trust document for this phone.
    pub laptop_key: String,
    /// The phone code whose keys perch already has.
    pub keys_posted: String,
    pub vault_line: String,
    pub strongbox: bool,
    pub challenge: String,
    /// MGF1 digest spec for the vault cipher ("" = keys made by app 0.16: sha256).
    pub vault_mgf_spec: String,
    pub update_check: i64,
    pub update_to: String,
    pub update_how: String,
    pub reported_code: i64,
    /// The phone's public keys (SPKI, base64), as the Keystore reports them.
    pub phone_vault: String,
    pub phone_answer: String,
}

impl Default for Data {
    fn default() -> Self {
        Data {
            server: None,
            last_event_id: -1,
            answered: BTreeMap::new(),
            laptop_key: String::new(),
            keys_posted: String::new(),
            vault_line: String::new(),
            strongbox: false,
            challenge: String::new(),
            vault_mgf_spec: String::new(),
            update_check: 0,
            update_to: String::new(),
            update_how: String::new(),
            reported_code: 0,
            phone_vault: String::new(),
            phone_answer: String::new(),
        }
    }
}

pub struct Prefs {
    path: PathBuf,
    pub d: Data,
}

impl Prefs {
    /// Loads `dir/perch-prefs.json`; if there is none yet, imports `legacy` (the Java app's
    /// SharedPreferences as JSON) and saves.
    pub fn open(dir: &Path, legacy: Option<&Value>) -> Prefs {
        let path = dir.join(FILE);
        match std::fs::read(&path) {
            Ok(b) => Prefs {
                d: serde_json::from_slice(&b).unwrap_or_default(),
                path,
            },
            Err(_) => {
                let mut p = Prefs {
                    path,
                    d: Data::default(),
                };
                if let Some(l) = legacy {
                    p.import_legacy(l);
                }
                let _ = p.save();
                p
            }
        }
    }

    pub fn import_legacy(&mut self, l: &Value) {
        let s = |k: &str| l.get(k).and_then(Value::as_str).map(str::to_string);
        let n = |k: &str| l.get(k).and_then(Value::as_i64);
        self.d.server = s("server");
        self.d.last_event_id = n("lastEventId").unwrap_or(-1);
        if let Some(a) =
            s("answered").and_then(|a| serde_json::from_str::<BTreeMap<String, Value>>(&a).ok())
        {
            self.d.answered = a
                .into_iter()
                .filter_map(|(k, v)| v.as_i64().map(|v| (k, v)))
                .collect();
        }
        self.d.laptop_key = s("laptopKey").unwrap_or_default();
        self.d.keys_posted = s("keysPosted").unwrap_or_default();
        self.d.vault_line = s("vaultLine").unwrap_or_default();
        self.d.strongbox = l.get("strongbox").and_then(Value::as_bool).unwrap_or(false);
        self.d.challenge = s("challenge").unwrap_or_default();
        self.d.vault_mgf_spec = s("vaultMgfSpec").unwrap_or_default();
        self.d.update_check = n("updateCheck").unwrap_or(0);
        self.d.update_to = s("updateTo").unwrap_or_default();
        self.d.update_how = s("updateHow").unwrap_or_default();
        self.d.reported_code = n("reportedCode").unwrap_or(0);
    }

    /// Atomic write (tmp + fsync + rename), owner-only.
    pub fn save(&self) -> std::io::Result<()> {
        let tmp = self.path.with_extension("json.tmp");
        {
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                o.mode(0o600);
            }
            let mut f = o.open(&tmp)?;
            f.write_all(&serde_json::to_vec(&self.d).unwrap_or_default())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &self.path)
    }

    /// `Prefs.server`: the address with a trailing slash; the build's default until changed.
    pub fn server(&self, default: &str) -> String {
        let s = self.d.server.as_deref().unwrap_or(default).trim();
        if s.is_empty() {
            String::new()
        } else if s.ends_with('/') {
            s.to_string()
        } else {
            format!("{s}/")
        }
    }

    /// `Prefs.setServer`: a new server starts without a last event.
    pub fn set_server(&mut self, url: &str) {
        self.d.server = Some(url.trim().to_string());
        self.d.last_event_id = -1;
        let _ = self.save();
    }

    pub fn answered(&self, id: &str) -> bool {
        self.d.answered.contains_key(id)
    }

    /// `Prefs.markAnswered`: drops what expired, keeps this id until it expires (at least 1 h).
    pub fn mark_answered(&mut self, id: &str, expires: i64, now: i64) -> std::io::Result<()> {
        self.d.answered.retain(|_, until| *until >= now);
        self.d
            .answered
            .insert(id.to_string(), expires.max(now + 3_600_000));
        self.save()
    }

    /// The OAEP MGF1 spec the vault cipher uses (keys made since 0.17 record "sha1").
    pub fn mgf_spec(&self) -> &str {
        if self.d.vault_mgf_spec == "sha1" {
            "sha1"
        } else {
            "sha256"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn server_and_replay_store() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = Prefs::open(dir.path(), None);
        assert_eq!(p.server("https://d.example"), "https://d.example/");
        assert_eq!(p.server(""), "");
        p.d.last_event_id = 9;
        p.set_server("  https://x.ts.net:4331  ");
        assert_eq!(p.server("https://d/"), "https://x.ts.net:4331/");
        assert_eq!(p.d.last_event_id, -1);

        let now = 10_000_000;
        p.d.answered.insert("old".into(), now - 1);
        p.mark_answered("kp-1", now + 10, now).unwrap();
        assert!(p.answered("kp-1") && !p.answered("old"));
        assert_eq!(p.d.answered["kp-1"], now + 3_600_000);
        p.mark_answered("kp-2", now + 9_000_000, now).unwrap();
        assert_eq!(p.d.answered["kp-2"], now + 9_000_000);

        // persisted, owner-only
        let again = Prefs::open(dir.path(), None);
        assert!(again.answered("kp-1") && again.answered("kp-2"));
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join(FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn imports_shared_preferences_once() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = json!({
            "server": "https://h.ts.net/", "lastEventId": 41, "answered": "{\"kp-a\":99999999999999}",
            "laptopKey": "LAPTOP", "keysPosted": "AAAA-BBBB-CCCC", "vaultLine": "Phone key …",
            "strongbox": true, "challenge": "Y2g=", "vaultMgfSpec": "sha1", "updateCheck": 5,
            "updateTo": "0.20 (abc)", "updateHow": "auto", "reportedCode": 19
        });
        let p = Prefs::open(dir.path(), Some(&legacy));
        assert_eq!(p.d.laptop_key, "LAPTOP");
        assert!(p.answered("kp-a"));
        assert_eq!(
            (p.d.last_event_id, p.d.reported_code, p.mgf_spec()),
            (41, 19, "sha1")
        );
        // a second start does not import again (the Rust file wins)
        let p2 = Prefs::open(dir.path(), Some(&json!({"laptopKey": "OTHER"})));
        assert_eq!(p2.d.laptop_key, "LAPTOP");
        let fresh = Prefs::open(tempfile::tempdir().unwrap().path(), None);
        assert_eq!(fresh.mgf_spec(), "sha256");
    }
}
