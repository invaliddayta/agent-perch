//! HTTPS (`web/tls.ts`): phones only allow the microphone and the clipboard on secure pages, and
//! the plain http address must keep working as a fallback, so every listener serves both on one
//! port: the first byte of a connection decides (0x16 = TLS handshake).
//!
//! Deviation: no internal loopback servers and TCP proxying as in tls.ts; the sniffing happens
//! in-process with `TcpStream::peek`, and a renewed certificate is swapped in atomically (open
//! connections keep theirs).
//!
//! The certificate is the one given in `WebOptions.tls` (reloaded when the files change), else
//! `tailscale cert` for this machine's tailnet name (or `PERCH_TLS_DOMAIN`), kept in
//! `PERCH_HOME/tls` (0700, key 0600) and renewed within 30 days of expiry. `PERCH_TLS=off`: plain HTTP.

use perch_core::fs_util::{mtime_ms, now_ms};
use perch_core::paths::Paths;
use perch_core::telemetry::day_of;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tokio_rustls::TlsAcceptor;

const DAY: u64 = 86_400_000;

struct Loaded {
    acceptor: TlsAcceptor,
    domain: String,
    until: u64,
    stamp: (u64, u64),
}

#[derive(Default)]
pub struct TlsState {
    cur: RwLock<Option<Loaded>>,
    last_error: RwLock<Option<String>>,
}

impl TlsState {
    pub fn acceptor(&self) -> Option<TlsAcceptor> {
        self.cur.read().unwrap().as_ref().map(|l| l.acceptor.clone())
    }
    pub fn domain(&self) -> Option<String> {
        self.cur.read().unwrap().as_ref().map(|l| l.domain.clone())
    }
    fn until(&self) -> Option<u64> {
        self.cur.read().unwrap().as_ref().map(|l| l.until)
    }
}

// ------------------------------------------------------------------ minimal DER walk

fn der_item(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *b.first()?;
    let l0 = *b.get(1)? as usize;
    let (len, hdr) = if l0 < 0x80 {
        (l0, 2)
    } else {
        let n = l0 & 0x7f;
        if n == 0 || n > 4 {
            return None;
        }
        let mut len = 0usize;
        for i in 0..n {
            len = (len << 8) | *b.get(2 + i)? as usize;
        }
        (len, 2 + n)
    };
    let body = b.get(hdr..hdr + len)?;
    Some((tag, body, &b[hdr + len..]))
}

fn time_ms(tag: u8, s: &[u8]) -> Option<u64> {
    let s = std::str::from_utf8(s).ok()?;
    let s = s.strip_suffix('Z')?;
    let (year, rest) = match tag {
        0x17 => {
            let y: i64 = s.get(0..2)?.parse().ok()?;
            (if y >= 50 { 1900 + y } else { 2000 + y }, s.get(2..)?)
        }
        0x18 => (s.get(0..4)?.parse().ok()?, s.get(4..)?),
        _ => return None,
    };
    let n = |i: usize| -> Option<i64> { rest.get(i..i + 2)?.parse().ok() };
    let (mo, d, h, mi, se) = (n(0)?, n(2)?, n(4)?, n(6)?, n(8).unwrap_or(0));
    // days from civil (Howard Hinnant)
    let y = if mo <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3600 + mi * 60 + se;
    u64::try_from(secs).ok().map(|s| s * 1000)
}

/// `validTo` of the first certificate in a PEM (ms since the epoch), or `None` if unreadable.
pub fn cert_not_after(pem: &[u8]) -> Option<u64> {
    let der = CertificateDer::pem_slice_iter(pem).next()?.ok()?;
    let (_, cert, _) = der_item(&der)?; // Certificate
    let (_, tbs, _) = der_item(cert)?; // TBSCertificate
    let mut rest = tbs;
    let (tag, _, r) = der_item(rest)?;
    if tag == 0xa0 {
        rest = r; // [0] version
    }
    let (_, _, r) = der_item(rest)?; // serial
    let (_, _, r) = der_item(r)?; // signature algorithm
    let (_, _, r) = der_item(r)?; // issuer
    let (_, validity, _) = der_item(r)?;
    let (_, _, r) = der_item(validity)?; // notBefore
    let (tag, t, _) = der_item(r)?;
    time_ms(tag, t)
}

fn acceptor(cert: &[u8], key: &[u8]) -> Result<TlsAcceptor, String> {
    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(cert).collect::<Result<_, _>>().map_err(|e| format!("certificate: {e}"))?;
    if certs.is_empty() {
        return Err("certificate: no PEM certificate".into());
    }
    let key = PrivateKeyDer::from_pem_slice(key).map_err(|e| format!("key: {e}"))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| e.to_string())?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

/// `tailnetName()`: PERCH_TLS_DOMAIN, else `tailscale status --json`, else the one cert in tls/.
pub fn tailnet_name(paths: &Paths, domain: Option<&str>) -> Option<String> {
    if let Some(d) = domain {
        return Some(d.to_string());
    }
    let r = crate::nodes::run_cmd("tailscale", &["status".into(), "--json".into()], None, std::time::Duration::from_secs(10));
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&r.out)
        && let Some(n) = v.get("Self").and_then(|s| s.get("DNSName")).and_then(|n| n.as_str())
    {
        let n = n.trim_end_matches('.');
        if !n.is_empty() {
            return Some(n.to_string());
        }
    }
    // tailscaled not up yet (boot): the one certificate we already have.
    let have: Vec<String> = std::fs::read_dir(paths.tls())
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().to_str().and_then(|f| f.strip_suffix(".crt")).map(str::to_string))
        .collect();
    (have.len() == 1).then(|| have[0].clone())
}

/// Where the certificate comes from.
#[derive(Debug, Clone)]
pub enum Source {
    /// `WebOptions.tls`: given files, reloaded when they change.
    Files { cert: PathBuf, key: PathBuf, domain: Option<String> },
    /// `tailscale cert` into PERCH_HOME/tls.
    Tailscale { domain: Option<String> },
}

fn load(state: &TlsState, cert: &Path, key: &Path, domain: &str) -> Result<bool, String> {
    let stamp = (mtime_ms(cert), mtime_ms(key));
    if let Some(l) = state.cur.read().unwrap().as_ref()
        && l.stamp == stamp
        && l.domain == domain
    {
        return Ok(false);
    }
    let c = std::fs::read(cert).map_err(|e| format!("{}: {e}", cert.display()))?;
    let k = std::fs::read(key).map_err(|e| format!("{}: {e}", key.display()))?;
    let until = cert_not_after(&c).unwrap_or(0);
    if until <= now_ms() {
        return Err(format!("{}: expired or unreadable certificate", cert.display()));
    }
    let a = acceptor(&c, &k)?;
    if let Some(old) = state.until()
        && state.domain().as_deref() == Some(domain)
        && until < old
    {
        return Ok(false); // an older certificate than ours: keep ours
    }
    *state.cur.write().unwrap() = Some(Loaded { acceptor: a, domain: domain.to_string(), until, stamp });
    println!("HTTPS for {domain} (certificate until {})", day_of(until));
    Ok(true)
}

/// One refresh (blocking): load/reload the certificate, fetching a new one if needed.
/// Returns whether HTTPS is on.
pub fn refresh(paths: &Paths, state: &TlsState, src: &Source, fetch: bool) -> bool {
    let res = match src {
        Source::Files { cert, key, domain } => {
            let d = domain.clone().unwrap_or_else(|| cert.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
            load(state, cert, key, &d)
        }
        Source::Tailscale { domain } => {
            let Some(domain) = tailnet_name(paths, domain.as_deref()) else { return state.acceptor().is_some() };
            let dir = paths.tls();
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            let crt = dir.join(format!("{domain}.crt"));
            let key = dir.join(format!("{domain}.key"));
            let have = std::fs::read(&crt).ok().and_then(|c| cert_not_after(&c)).unwrap_or(0);
            let mut error = None;
            if fetch && have.saturating_sub(now_ms()) < 30 * DAY {
                let r = crate::nodes::run_cmd(
                    "tailscale",
                    &["cert".into(), "--cert-file".into(), crt.to_string_lossy().into_owned(), "--key-file".into(), key.to_string_lossy().into_owned(), domain.clone()],
                    None,
                    std::time::Duration::from_secs(120),
                );
                if r.code != Some(0) {
                    let t = if !r.err.trim().is_empty() { r.err } else { r.out };
                    error = Some(t.trim().lines().next().unwrap_or("tailscale cert failed").to_string());
                }
                if key.exists() {
                    let _ = std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600));
                }
            }
            let r = load(state, &crt, &key, &domain);
            if let Some(e) = error {
                if state.acceptor().is_some() {
                    eprintln!("tailscale cert {domain} (keeping the current one): {e}");
                } else {
                    let mut last = state.last_error.write().unwrap();
                    if last.as_deref() != Some(e.as_str()) {
                        eprintln!("no HTTPS yet: tailscale cert {domain}: {e} (retrying every minute; said once)");
                    }
                    *last = Some(e);
                }
            }
            r
        }
    };
    if let Err(e) = res {
        let mut last = state.last_error.write().unwrap();
        if last.as_deref() != Some(e.as_str()) {
            eprintln!("perch web: TLS: {e}");
        }
        *last = Some(e);
    }
    state.acceptor().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn openssl(dir: &Path, days: u32) -> Option<(PathBuf, PathBuf)> {
        let (crt, key) = (dir.join("h.crt"), dir.join("h.key"));
        let ok = std::process::Command::new("openssl")
            .args(["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-subj", "/CN=h", "-days", &days.to_string(), "-keyout"])
            .arg(&key)
            .arg("-out")
            .arg(&crt)
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?
            .success();
        ok.then_some((crt, key))
    }

    #[test]
    fn reloads_when_the_files_change() {
        let t = tempfile::tempdir().unwrap();
        let Some((crt, key)) = openssl(t.path(), 20) else { return eprintln!("SKIP: no openssl") };
        let paths = Paths::new(t.path().join("home"));
        let st = TlsState::default();
        let src = Source::Files { cert: crt.clone(), key: key.clone(), domain: Some("h.example".into()) };
        assert!(refresh(&paths, &st, &src, false));
        let first = st.until().unwrap();
        assert_eq!(st.domain().as_deref(), Some("h.example"));
        // Unchanged files: nothing reloaded.
        assert!(!load(&st, &crt, &key, "h.example").unwrap());
        // A renewed certificate on disk is picked up.
        std::thread::sleep(std::time::Duration::from_millis(20));
        openssl(t.path(), 90).unwrap();
        assert!(refresh(&paths, &st, &src, false));
        assert!(st.until().unwrap() > first + 60 * DAY);
        // A broken file keeps the working certificate.
        std::fs::write(&crt, "garbage").unwrap();
        assert!(refresh(&paths, &st, &src, false));
        assert!(st.acceptor().is_some());
    }

    #[test]
    fn utc_times() {
        assert_eq!(time_ms(0x17, b"700101000000Z"), Some(0));
        assert_eq!(time_ms(0x17, b"231114221320Z"), Some(1_700_000_000_000));
        assert_eq!(time_ms(0x18, b"20231114221320Z"), Some(1_700_000_000_000));
        assert_eq!(day_of(1_700_000_000_000), "2023-11-14");
    }
}
