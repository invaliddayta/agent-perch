//! `perch install` and `perch uninstall`: systemd user units (`perch-web.service` with `UMask=0077`,
//! `perch-boss.service` with normal umask), global Pi extension loader pointing to `pi-ext/perch.ts`,
//! `install.json` persistence & merge, wildcard host refusal, `--dry-run` / `--no-start`.

use crate::fs_util::{read_json, write_json, write_text};
use crate::launch::global_ext_path;
use crate::paths::{user_home, Paths};
use perch_types::InstallOptions;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const UNITS: [&str; 2] = ["perch-web", "perch-boss"];

pub fn unit_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home().join(".config"));
    base.join("systemd").join("user")
}

fn run_cmd(cmd: &str, args: &[&str]) -> (bool, String, String) {
    match Command::new(cmd).args(args).output() {
        Ok(o) => (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).trim().to_string(),
            String::from_utf8_lossy(&o.stderr).trim().to_string(),
        ),
        Err(e) => (false, String::new(), e.to_string()),
    }
}

fn parse_version(s: &str) -> Option<(u32, u32)> {
    let caps = crate::re!(r"(\d+)\.(\d+)").captures(s)?;
    Some((caps[1].parse().ok()?, caps[2].parse().ok()?))
}

fn at_least(got: Option<(u32, u32)>, want: (u32, u32)) -> bool {
    got.is_some_and(|v| v >= want)
}

/// This machine's Tailscale IPv4 address, if Tailscale is running.
pub fn tailscale_ip() -> Option<String> {
    let (ok, out, _) = run_cmd("tailscale", &["ip", "-4"]);
    out.lines().next().filter(|s| ok && !s.is_empty()).map(ToString::to_string)
}

/// Prerequisite checks: tmux >= 3.2, pi >= 1.1, systemd user manager; notes for linger & Tailscale.
pub fn checks() -> (Vec<String>, Vec<String>) {
    let mut errors = Vec::new();
    let mut notes = Vec::new();

    let (tmux_ok, tmux_out, _) = run_cmd("tmux", &["-V"]);
    if !tmux_ok {
        errors.push("tmux is missing: install tmux 3.2 or newer".to_string());
    } else if !at_least(parse_version(&tmux_out), (3, 2)) {
        errors.push(format!("{tmux_out} is too old: perch needs tmux 3.2 or newer"));
    }

    let (pi_ok, pi_out, _) = run_cmd("pi", &["--version"]);
    if !pi_ok {
        errors.push("pi is missing: install pi (https://pi.dev), start it once and log in to a provider (/login)".to_string());
    } else if !at_least(parse_version(&pi_out), (1, 1)) {
        errors.push(format!("pi {pi_out} is too old: perch needs pi 1.1 or newer"));
    }

    let (sc_ok, _, _) = run_cmd("systemctl", &["--user", "show-environment"]);
    if !sc_ok {
        errors.push("no systemd user manager (systemctl --user): perch install needs one".to_string());
    }

    let user = std::env::var("USER").unwrap_or_default();
    if !user.is_empty() {
        let (l_ok, l_out, _) = run_cmd("loginctl", &["show-user", &user, "-p", "Linger", "--value"]);
        if l_ok && l_out != "yes" {
            notes.push(format!(
                "Linger is off: perch stops when you log out and starts only when you log in. To keep it running: loginctl enable-linger {user}"
            ));
        }
    }

    if crate::identity::find_bwrap().is_none() {
        notes.push("bubblewrap (bwrap) is missing: default worker sandboxing ('none') requires bwrap. Install bubblewrap or set forceHostIdentity in ~/.perch/settings.json.".to_string());
    } else if crate::identity::bwrap_usable().is_none() {
        notes.push("bubblewrap (bwrap) cannot create unprivileged user namespaces on this host (common on Ubuntu 24.04+ with AppArmor userns restrictions). Sandboxed workers will fail until unprivileged userns are permitted for bwrap or forceHostIdentity is enabled.".to_string());
    }

    let (ts_ok, _, _) = run_cmd("tailscale", &["version"]);
    if !ts_ok {
        notes.push("No Tailscale: the dashboard listens on 127.0.0.1 only. For your phone, and for HTTPS (needed for the microphone), see the README.".to_string());
    }
    (errors, notes)
}

/// Generate the global Pi extension loader (`~/.pi/agent/extensions/perch.ts`) pointing to `pi-ext/perch.ts`.
pub fn loader_script(ext: &Path, perch_home: &Path, root: &Path) -> String {
    let h_json = serde_json::Value::from(perch_home.to_string_lossy().trim_end_matches('/')).to_string();
    let ext_json = serde_json::Value::from(ext.to_string_lossy()).to_string();
    format!(
        // `\x20`: a line continuation would eat the space before each `*` (TS writes " * ").
        "/**\n\
         \x20* perch ({}): loads the perch extension into every pi. Written by `perch install`.\n\
         \x20* Without a role perch is dormant and only announces itself, so the dashboard can adopt the session.\n\
         \x20* Remove this file (or run `perch uninstall`) to turn that off; boss and workers then load perch with -e.\n\
         \x20*/\n\
         export default async function perch(pi: unknown) {{\n\
         \tconst home = (process.env.PERCH_HOME || {h_json}).replace(/\\/+$/, \"\");\n\
         \tconst other = home !== {h_json} && process.env.PERCH_EXT;\n\
         \tconst mod = await import(other || {ext_json});\n\
         \treturn mod.default(pi);\n\
         }}\n",
        root.display()
    )
}

fn env_lines(pairs: &[(&str, Option<&str>)]) -> String {
    pairs
        .iter()
        .filter_map(|(k, v)| v.filter(|s| !s.is_empty()).map(|s| format!("Environment={k}={s}")))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Generate `(perch-web.service, perch-boss.service)` unit contents.
/// `perch-web.service` sets `UMask=0077`; `perch-boss.service` keeps normal umask.
pub fn unit_files(
    o: &InstallOptions,
    root: &Path,
    perch_bin: &Path,
    path_env: &str,
    perch_home: &Path,
) -> (String, String) {
    let default_home = user_home().join(".perch");
    let home_env = (perch_home != default_home).then(|| perch_home.to_string_lossy().into_owned());
    let common = env_lines(&[("PATH", Some(path_env)), ("PERCH_HOME", home_env.as_deref())]);
    let port_str = o.port.to_string();
    let web_env = env_lines(&[
        ("PERCH_HOST", Some(o.host.as_str())),
        ("PERCH_PORT", Some(port_str.as_str())),
        ("PERCH_PUBLIC_URL", o.public_url.as_deref()),
        ("PERCH_STT_MODEL", o.stt_model.as_deref()),
        ("PERCH_HOSTNAMES", o.hostnames.as_deref()),
    ]);
    let url = o.public_url.clone().unwrap_or_else(|| format!("http://{}:{}/", o.host, o.port));

    let web_unit = format!(
        "[Unit]\n\
         Description=perch dashboard: {url}\n\n\
         [Service]\n\
         Type=simple\n\
         WorkingDirectory={}\n\
         {common}\n\
         {web_env}\n\
         ExecStart={} web\n\
         # What it writes (chat, uploads, telemetry, dictation) is private. Not the boss's unit: its tmux\n\
         # hands the umask to every worker, and their builds and checkouts need the usual one.\n\
         UMask=0077\n\
         Restart=always\n\
         RestartSec=5\n\
         # Only this process: the boss and the workers live in tmux and keep running across restarts.\n\
         KillMode=process\n\n\
         [Install]\n\
         WantedBy=default.target\n",
        root.display(),
        perch_bin.display(),
    );

    let boss_unit = format!(
        "[Unit]\n\
         Description=perch boss: start or resume the boss in tmux session \"boss\"\n\
         Wants=perch-web.service\n\
         After=perch-web.service\n\n\
         [Service]\n\
         Type=oneshot\n\
         RemainAfterExit=yes\n\
         WorkingDirectory={}\n\
         {common}\n\
         # --wait-online: at boot, wait (at most 3 min) for the network, so the boss's first turn reaches its model.\n\
         ExecStart={} boss --wait-online\n\
         # The tmux server and every pi have their own scopes; never kill anything when this unit stops.\n\
         KillMode=process\n\n\
         [Install]\n\
         WantedBy=default.target\n",
        root.display(),
        perch_bin.display(),
    );

    (web_unit, boss_unit)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PartialInstallOptions {
    pub host: Option<String>,
    pub port: Option<i64>,
    pub public_url: Option<String>,
    pub stt_model: Option<String>,
    pub hostnames: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedInstallArgs {
    pub opts: PartialInstallOptions,
    pub dry_run: bool,
    pub no_start: bool,
}

pub fn parse_install_args(argv: &[String]) -> Result<ParsedInstallArgs, String> {
    let mut out = ParsedInstallArgs::default();
    let mut i = 0;
    while i < argv.len() {
        let a = argv[i].as_str();
        let next_val = |idx: &mut usize, flag: &str| -> Result<String, String> {
            *idx += 1;
            argv.get(*idx).cloned().ok_or_else(|| format!("{flag} needs a value"))
        };
        match a {
            "--host" => out.opts.host = Some(next_val(&mut i, a)?),
            "--port" => {
                let raw = next_val(&mut i, a)?;
                out.opts.port = Some(raw.parse().map_err(|_| format!("--port: {raw} is not a port"))?);
            }
            "--public-url" => out.opts.public_url = Some(next_val(&mut i, a)?),
            "--hostnames" => out.opts.hostnames = Some(next_val(&mut i, a)?),
            "--stt-model" => {
                let v = next_val(&mut i, a)?;
                // `join` keeps an absolute `v` as it is.
                let abs = std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(&v);
                out.opts.stt_model = Some(if v.is_empty() { v } else { abs.to_string_lossy().into_owned() });
            }
            "--dry-run" => out.dry_run = true,
            "--no-start" => out.no_start = true,
            other => return Err(format!("unknown option {other}")),
        }
        i += 1;
    }
    Ok(out)
}

pub fn is_wildcard_host(host: &str) -> bool {
    matches!(host, "0.0.0.0" | "::" | "[::]" | "*")
}

/// Merge CLI install flags over persisted `install.json`, validate port and refuse wildcard hosts.
pub fn merge_install_options(
    paths: &Paths,
    partial: &PartialInstallOptions,
    default_host: Option<String>,
) -> Result<InstallOptions, String> {
    let saved = read_json::<serde_json::Value>(&paths.install()).unwrap_or_default();
    let saved_str = |k: &str| saved.get(k).and_then(|v| v.as_str()).map(ToString::to_string);
    let saved_port = saved.get("port").and_then(|v| v.as_i64());

    let host = partial.host.clone().or_else(|| saved_str("host")).or(default_host);
    let host = host.unwrap_or_else(|| "127.0.0.1".to_string());

    let port_i64 = partial.port.or(saved_port).unwrap_or(4320);
    if !(1..=65535).contains(&port_i64) {
        return Err(format!("--port: {port_i64} is not a port"));
    }
    if is_wildcard_host(&host) {
        return Err(
            "perch has no login: anyone who reaches the dashboard can type into your terminals. Give it 127.0.0.1 or a private (e.g. Tailscale) address, not all interfaces.".into()
        );
    }

    let opt_str = |cli: &Option<String>, key: &str| cli.clone().or_else(|| saved_str(key)).filter(|s| !s.is_empty());

    Ok(InstallOptions {
        host,
        port: port_i64 as u16,
        public_url: opt_str(&partial.public_url, "publicUrl"),
        stt_model: opt_str(&partial.stt_model, "sttModel"),
        hostnames: opt_str(&partial.hostnames, "hostnames"),
    })
}

/// Execute `perch install`, writing `install.json`, the global Pi loader, and systemd user units.
pub fn install(paths: &Paths, argv: &[String], root: &Path, perch_bin: &Path) -> i32 {
    let parsed = match parse_install_args(argv) {
        Ok(p) => p,
        Err(e) => {
            eprintln!(
                "{e}\nusage: perch install [--host ADDRESS] [--port N] [--public-url URL] [--hostnames A,B] [--stt-model DIR] [--no-start] [--dry-run]"
            );
            return 2;
        }
    };
    let opts = match merge_install_options(paths, &parsed.opts, tailscale_ip()) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("✗ {e}");
            return 1;
        }
    };

    let (errors, mut notes) = checks();
    let stt_dir = opts
        .stt_model
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| paths.models_dir().join("fluid-speech-pro-fp16"));
    if !stt_dir.join("encoder_fp16.safetensors").exists() {
        let extra = opts.stt_model.as_deref().map(|s| format!(" {s}")).unwrap_or_default();
        notes.push(format!(
            "Optional dictation (mic) weights not found in {}: see docs/STT.md, then run scripts/prepare-stt.sh{extra} to verify weights and warm the GPU cache.",
            stt_dir.display()
        ));
    }
    for e in &errors {
        eprintln!("✗ {e}");
    }
    if !errors.is_empty() {
        return 1;
    }

    let ext = root.join("pi-ext").join("perch.ts");
    let global_ext = global_ext_path();
    let loader = loader_script(&ext, &paths.root, root);
    let path_env =
        std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".to_string());
    let (web_unit, boss_unit) = unit_files(&opts, root, perch_bin, &path_env, &paths.root);
    let udir = unit_dir();

    if parsed.dry_run {
        println!("# {}\n{loader}", global_ext.display());
        println!("# {}\n{web_unit}", udir.join("perch-web.service").display());
        println!("# {}\n{boss_unit}", udir.join("perch-boss.service").display());
        return 0;
    }

    if let Err(e) = fs::create_dir_all(&paths.root).and_then(|_| write_json(&paths.install(), &opts)) {
        eprintln!("✗ failed to write install.json: {e}");
        return 1;
    }
    if let Err(e) = write_text(&global_ext, &loader) {
        eprintln!("✗ failed to write {}: {e}", global_ext.display());
        return 1;
    }
    println!("✓ pi extension loader: {}", global_ext.display());

    if let Err(e) = write_text(&udir.join("perch-web.service"), &web_unit)
        .and_then(|_| write_text(&udir.join("perch-boss.service"), &boss_unit))
    {
        eprintln!("✗ failed to write systemd units: {e}");
        return 1;
    }
    println!("✓ systemd user units: perch-web.service, perch-boss.service in {}", udir.display());

    let sc = |args: &[&str]| -> bool {
        let (ok, _, err) = run_cmd("systemctl", &[&["--user"], args].concat());
        if !ok {
            eprintln!("systemctl --user {}: {err}", args.join(" "));
        }
        ok
    };
    if !sc(&["daemon-reload"]) || !sc(&["enable", "perch-web.service", "perch-boss.service"]) {
        return 1;
    }
    if !parsed.no_start {
        let (active, _, _) = run_cmd("systemctl", &["--user", "is-active", "--quiet", "perch-web"]);
        let verb = if active { "restart" } else { "start" };
        if !sc(&[verb, "perch-web.service"]) || !sc(&["start", "perch-boss.service"]) {
            return 1;
        }
    }

    let url = opts.public_url.clone().unwrap_or_else(|| format!("http://{}:{}/", opts.host, opts.port));
    let local_extra = if opts.host == "127.0.0.1" {
        String::new()
    } else {
        format!("\n              http://127.0.0.1:{}/ (this machine)", opts.port)
    };
    println!(
        "\nperch is {}.\n  dashboard:  {url}{local_extra}\n  boss:       tmux attach -t boss       (or talk to it in the dashboard's chat)\n  from a shell: {} say \"hello\"\n  data:       {}\n  logs:       journalctl --user -u perch-web -u perch-boss",
        if parsed.no_start { "installed (not started)" } else { "running" },
        perch_bin.display(),
        paths.root.display(),
    );
    for n in notes {
        println!("\nnote: {n}");
    }
    0
}

/// Remove systemd user units and the global Pi extension loader; leave data & running tmux alone.
pub fn uninstall(paths: &Paths) -> i32 {
    let _ = run_cmd("systemctl", &["--user", "disable", "--now", "perch-web.service", "perch-boss.service"]);
    let udir = unit_dir();
    for u in UNITS {
        let _ = fs::remove_file(udir.join(format!("{u}.service")));
    }
    let _ = run_cmd("systemctl", &["--user", "daemon-reload"]);
    let global_ext = global_ext_path();
    let _ = fs::remove_file(&global_ext);
    println!(
        "Removed the units and {}.\n\
         The boss and the workers still run in tmux (tmux ls); end them with tmux kill-session -t <name>.\n\
         Your data stays in {}.",
        global_ext.display(),
        paths.root.display(),
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn install_options_merge_and_wildcard_refusal() {
        let tmp = tempdir().unwrap();
        let paths = Paths::new(tmp.path());

        // Persist initial install.json
        let initial = InstallOptions {
            host: "100.64.0.1".into(),
            port: 4321,
            public_url: Some("https://box.ts.net".into()),
            stt_model: None,
            hostnames: Some("box.ts.net".into()),
        };
        write_json(&paths.install(), &initial).unwrap();

        // Merge with empty CLI preserves saved values
        let merged = merge_install_options(&paths, &PartialInstallOptions::default(), None).unwrap();
        assert_eq!(merged, initial);

        // Empty string clears optional fields
        let cleared = merge_install_options(
            &paths,
            &PartialInstallOptions {
                public_url: Some(String::new()),
                hostnames: Some(String::new()),
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert!(cleared.public_url.is_none());
        assert!(cleared.hostnames.is_none());
        assert_eq!(cleared.host, "100.64.0.1");

        // Wildcard hosts refused
        for bad in ["0.0.0.0", "::", "[::]", "*"] {
            let err = merge_install_options(
                &paths,
                &PartialInstallOptions {
                    host: Some(bad.into()),
                    ..Default::default()
                },
                None,
            )
            .unwrap_err();
            assert!(err.contains("perch has no login"));
        }

        // Invalid port refused
        assert!(merge_install_options(
            &paths,
            &PartialInstallOptions {
                port: Some(0),
                ..Default::default()
            },
            None,
        )
        .is_err());
    }

    #[test]
    fn units_and_loader_match_security_invariants() {
        let o = InstallOptions {
            host: "127.0.0.1".into(),
            port: 4320,
            public_url: None,
            stt_model: None,
            hostnames: None,
        };
        let (web, boss) = unit_files(
            &o,
            Path::new("/opt/perch"),
            Path::new("/opt/perch/bin/perch"),
            "/usr/bin:/bin",
            Path::new("/tmp/custom-perch"),
        );
        assert!(web.contains("UMask=0077"));
        assert!(web.contains("KillMode=process"));
        assert!(web.contains("ExecStart=/opt/perch/bin/perch web"));
        assert!(web.contains("Environment=PERCH_HOME=/tmp/custom-perch"));

        assert!(!boss.contains("UMask="));
        assert!(boss.contains("Type=oneshot"));
        assert!(boss.contains("KillMode=process"));
        assert!(boss.contains("ExecStart=/opt/perch/bin/perch boss --wait-online"));

        let ldr = loader_script(
            Path::new("/opt/perch/pi-ext/perch.ts"),
            Path::new("/home/u/.perch"),
            Path::new("/opt/perch"),
        );
        assert!(ldr.contains("/opt/perch/pi-ext/perch.ts"));
        // Byte for byte what TS `perch install` wrote, so the loader never changes shape.
        assert!(ldr.starts_with("/**\n * perch (/opt/perch): loads"), "{ldr}");
        assert!(ldr.contains("\n */\nexport default async function perch(pi: unknown) {\n\tconst home"), "{ldr}");
        assert!(ldr.contains("process.env.PERCH_EXT"));
    }

    #[test]
    fn parse_install_flags() {
        let args: Vec<String> = vec![
            "--host", "127.0.0.1",
            "--port", "4444",
            "--public-url", "https://p.ts.net",
            "--dry-run",
            "--no-start",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed = parse_install_args(&args).unwrap();
        assert_eq!(parsed.opts.host.as_deref(), Some("127.0.0.1"));
        assert_eq!(parsed.opts.port, Some(4444));
        assert!(parsed.dry_run && parsed.no_start);
    }
}
