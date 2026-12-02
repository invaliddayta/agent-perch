//! `perch web`: build [`perch_web::WebOptions`] from the TS environment variables and serve.
//!
//!   PERCH_HOST (127.0.0.1)  PERCH_PORT (4320; 0 = any free port, tests)
//!   PERCH_LOCAL_PORT        with PERCH_HOST set to another address, also plain http on 127.0.0.1
//!                           at this port (default PERCH_PORT; "off" for none)
//!   PERCH_HOSTNAMES         more accepted Host names, comma-separated
//!   PERCH_WEB_DIST          the prebuilt UI (never built or wiped here)
//!   PERCH_TLS_CERT/_KEY     PEM files for HTTPS (PERCH_TLS=off: none); PERCH_TLS_LISTEN (host:port)
//!                           defaults to the main address. Certificate fetching/renewal is perch-web's.

use perch_core::Paths;
use perch_web::{TlsOptions, WebOptions};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

fn addr(host: &str, port: u16) -> Result<SocketAddr, String> {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    let ip: IpAddr = h
        .parse()
        .map_err(|_| format!("PERCH_HOST: {host} is not an IP address"))?;
    Ok(SocketAddr::new(ip, port))
}

fn port(name: &str, raw: &str) -> Result<u16, String> {
    raw.trim()
        .parse::<u16>()
        .map_err(|_| format!("{name}: {raw} is not a port"))
}

/// The default UI bundle: `<app root>/web-dist`, else `<app root>/target/web-dist` (scripts/build-web.sh).
fn default_dist() -> PathBuf {
    let root = perch_core::node::app_root();
    let installed = root.join("web-dist");
    if installed.is_dir() {
        installed
    } else {
        root.join("target").join("web-dist")
    }
}

pub fn options(paths: &Paths) -> Result<WebOptions, String> {
    let host = env("PERCH_HOST").unwrap_or_else(|| "127.0.0.1".into());
    if perch_core::install::is_wildcard_host(&host) {
        return Err("perch has no login: anyone who reaches the dashboard can type into your terminals. Give it 127.0.0.1 or a private (e.g. Tailscale) address, not all interfaces.".into());
    }
    let main_port = port(
        "PERCH_PORT",
        &env("PERCH_PORT").unwrap_or_else(|| "4320".into()),
    )?;
    let mut listen = vec![addr(&host, main_port)?];
    let local = env("PERCH_LOCAL_PORT");
    if host != "127.0.0.1" && local.as_deref() != Some("off") {
        let lp = match local.as_deref() {
            Some(p) => port("PERCH_LOCAL_PORT", p)?,
            None => main_port,
        };
        listen.push(addr("127.0.0.1", lp)?);
    }
    let tls = match (
        env("PERCH_TLS").as_deref(),
        env("PERCH_TLS_CERT"),
        env("PERCH_TLS_KEY"),
    ) {
        (Some("off"), _, _) => None,
        (_, Some(cert), Some(key)) => {
            let at = match env("PERCH_TLS_LISTEN") {
                Some(l) => l
                    .parse::<SocketAddr>()
                    .map_err(|_| format!("PERCH_TLS_LISTEN: {l} is not host:port"))?,
                None => listen[0],
            };
            Some(TlsOptions {
                listen: at,
                cert: cert.into(),
                key: key.into(),
            })
        }
        _ => None,
    };
    let hostnames = env("PERCH_HOSTNAMES")
        .map(|s| {
            s.split(',')
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty())
                .collect()
        })
        .unwrap_or_default();
    Ok(WebOptions {
        home: paths.root.clone(),
        dist: env("PERCH_WEB_DIST")
            .map(PathBuf::from)
            .unwrap_or_else(default_dist),
        listen,
        tls,
        hostnames,
    })
}

pub fn run(paths: &Paths) -> i32 {
    let opts = match options(paths) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("perch web: {e}");
            return 1;
        }
    };
    // Before any thread exists: one glibc arena keeps idle RSS ~25 MB (see perch_web::tune_allocator).
    perch_web::tune_allocator();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("perch web: {e}");
            return 1;
        }
    };
    match rt.block_on(perch_web::serve(opts)) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("perch web: {e:#}");
            1
        }
    }
}
