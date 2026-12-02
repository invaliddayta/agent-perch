# Agent Perch

**One boss, many workers, all [pi](https://pi.dev) — built in Rust + WebAssembly.** You talk to the boss; the boss orchestrates sandboxed workers across your Linux machine(s) and escalates only decisions you need to make.

> Earlier TypeScript/Bun v2 and v1 releases live in git history (v1 tag: [`v0.1.0`](https://github.com/invaliddayta/agent-perch/releases/tag/v0.1.0)).

Perch turns [pi](https://pi.dev) into a small autonomous engineering team on your own Linux machine(s). The boss runs in tmux session `boss`, spawns workers in `bwrap` guardrail sandboxes and systemd scopes, answers their routine questions, tracks spend and milestones, schedules recurring routines, and surfaces visual/3D media reviews and optional biometric approval requests in a fast phone-first dashboard.

![The dashboard on a desktop: questions for you, workers with headlines and milestones, the boss chat](docs/desktop.png)

<p align="center">
<img src="docs/phone-boss.png" width="260" alt="The boss chat on a phone">
&nbsp;&nbsp;
<img src="docs/phone-overview.png" width="260" alt="The overview on a phone">
</p>

## Highlights

- **Single Rust binary + WASM frontend:** One `perch` binary handles the CLI, Axum/rustls dashboard server (`perch web`), pi extension stdio bridge (`perch ext-bridge`), remote node commands, and sandbox wrappers. The UI is compiled to four lean WebAssembly modules (`perch-ui`, `perch-term`, `perch-settings`, and a lazy WebGL2 `perch-viewer` for `.glb` 3D models).
- **Boss & `bwrap` worker sandboxes:** Workers run inside declarative [bubblewrap (`bwrap`)](docs/SANDBOX.md) guardrail sandboxes by default (`none`), mounting configured `workspaceRoots` (default `projects`, `workflows`, `work`) + `tmp`, with optional `host` execution or custom profiles in `~/.perch/sandboxes.json`.
- **Resilient process isolation:** Every agent runs in its own tmux session and transient `systemd-run --user --scope` with `OOMPolicy=continue`. Restarting the dashboard never kills workers; an OOM inside a worker command kills only that command.
- **Plain files, no database:** Primary state lives in `~/.perch` as JSON, JSONL, and Markdown (host telemetry defaults to `~/data/perch/telemetry`, opt-in dictation audio to `~/data/voice/perch-dictation`, and `jobBroker` task workspaces to `~/workflows/<host>/<agent>`). Zero extra LLM calls — headlines and milestones are reported directly by the agents.
- **Remote nodes:** Spawn and monitor workers on secondary Linux machines over Tailscale + SSH (`perch node add` or `/node.sh`).
- **Scheduled routines & visual reviews:** One-off (`perch at`) and recurring (`perch every`) schedules fired by `perch web`'s schedule loop (`schedule.json`, active while `perch web` is running), plus rich media review bundles (images, audio, video, and interactive WebGL2 `.glb` 3D models). Note: in default mode without an external `jobBroker`, run `perch review add` and `perch at`/`schedule` from your shell or a `host` worker.
- **Optional biometric approval relay & Android app:** End-to-end signed and encrypted approval relay ([protocol docs](docs/APPROVALS.md), [reference client](examples/approval-client.py)) paired with a Gradle-free Rust+Java [Android companion app](docs/ANDROID.md).
- **Optional local GPU speech-to-text:** Pluggable stdin/stdout STT worker protocol ([STT docs](docs/STT.md)) with an included tinygrad Parakeet TDT 0.6B v3 FP16 reference worker and customizable `~/.perch/stt-jargon.json` vocabulary. Dictation audio saving is **off by default**.

## Requirements

- **Linux with systemd user manager** (`systemctl --user` and `systemd-run --user --scope`). macOS and WSL without systemd are not supported.
- **tmux** 3.2+
- **bubblewrap (`bwrap`)** with unprivileged user namespaces enabled for default worker sandboxing (on Ubuntu 24.04+, see AppArmor userns settings or `forceHostIdentity`).
- **[pi](https://pi.dev)** coding agent logged into your model provider(s)
- **Build toolchain:** either **Nix** (`flake.nix` supports `x86_64-linux` and pins Rust, `wasm32-unknown-unknown`, `wasm-bindgen-cli 0.2.130`, `binaryen`) or **Rust** (edition 2024, `wasm32-unknown-unknown` target, `wasm-bindgen-cli 0.2.130` matching `crates/perch-ui/Cargo.lock`, `wasm-opt`)
- **Optional (required for remote nodes & HTTPS):** [Tailscale](https://tailscale.com) for private phone access, automatic HTTPS certificates, and remote worker nodes; `nvidia-smi` for GPU telemetry tiles.

## Quickstart

### Option A: Build & install with Nix (`x86_64-linux`)
```bash
git clone https://github.com/invaliddayta/agent-perch.git ~/agent-perch
cd ~/agent-perch
nix build .#default

# Localhost-only (recommended to start):
./result/bin/perch install --host 127.0.0.1
# Or omit --host to bind your Tailscale IP (see Tailscale note below):
# ./result/bin/perch install
```
Keep `./result` (or register a Nix GC root) so `nix-collect-garbage` does not remove the `/nix/store` paths referenced by the generated systemd units. `.#default` is a lean host-only bundle (`bin/perch`, `web-dist`, `pi-ext`, `scripts/node.sh`); use `nix build .#with-nodes` if you use remote nodes (`x86_64`/`aarch64` static musl binaries) or want the Nix-packaged GPU STT worker (first cold build compiles cross-toolchains). Use `nix develop` for an interactive development shell.

### Option B: Build & install with Cargo
```bash
git clone https://github.com/invaliddayta/agent-perch.git ~/agent-perch
cd ~/agent-perch
cargo build --release -p perch-cli
./scripts/build-web.sh target/web-dist

# Run from the repository checkout: generated systemd units set WorkingDirectory
# to this checkout and automatically serve target/web-dist.
./target/release/perch install --host 127.0.0.1
```

Optional — keep agents running when logged out and start at boot:
```bash
loginctl enable-linger "$USER"
```

> **Tailscale default bind warning:** When Tailscale is running and `--host` is omitted, `perch install` binds your Tailscale IP by default. Because Perch has no built-in login, every tailnet peer permitted by your Tailscale ACLs can open terminals. Pass `--host 127.0.0.1` if you only want localhost access.

`perch install` writes:
1. `~/.pi/agent/extensions/perch.ts` — thin loader that launches `perch ext-bridge`.
2. `perch-web.service` and `perch-boss.service` user units, enabled and started.

Install flags (remembered in `~/.perch/install.json`):
```bash
perch install --host 127.0.0.1
perch install --port 4400
perch install --public-url https://box.example.ts.net/
perch install --dry-run
```

### Local dry-run / development server
Run an isolated instance without touching `~/.perch` or your live tmux server:
```bash
PERCH_HOME=/tmp/perch-dev \
PERCH_TMUX_SOCKET=perch-dev \
PERCH_WEB_DIST="$PWD/target/web-dist" \
PERCH_PORT=4321 \
PERCH_TLS=off \
  ./target/release/perch web
```

## Remote Nodes

You can run workers on secondary Linux machines while managing them from the main hub dashboard:

1. **Prerequisites:** Both the hub and the remote node must be connected to the same **Tailscale** tailnet, with HTTPS enabled on the hub (`/node.sh` is served over HTTPS only). Remote nodes need a statically linked `perch`. With a Nix-built hub, build `nix build .#with-nodes` for any node, whatever its architecture: the lean `.#default` binary is linked against the Nix store and does not start on a machine without the same store paths. A Cargo-built hub can serve same-architecture nodes that have a compatible glibc.
2. **Bootstrap a node:** Run the hub's bootstrap script on the secondary machine (replace the URL with your hub's HTTPS URL):
   ```bash
   curl -fsSL https://your-hub.example.ts.net/node.sh | bash
   ```
   The script installs the hub's restricted SSH authorized key and prints the exact `perch node add ...` command to run on the hub.
3. **Manage nodes from the hub:**
   ```bash
   perch node add <name> <user@tailscale-host>
   perch node list
   perch node ssh <name> '<command>'
   perch node rm <name>
   ```
   Once added, the boss can spawn workers on that node (`spawn` with `node`), and `perch` syncs binaries into `~/.local/state/perch-rust/current` on the remote host.

## CLI Reference

```text
perch install | uninstall                 Install or remove systemd units & pi extension loader
perch boss                                Start or resume the boss session
perch status                              One-line status table for every agent
perch say <message>                       Send a chat message to the boss
perch notify <agent> <text>               Deliver an inbox notification to an agent
perch spawn <name> <brief> [--node N]     Spawn a worker directly from the shell
perch at <when> <target> <msg>            Schedule a one-off message/wake-up
perch every <cal> <target> <msg|--spawn>  Schedule a recurring systemd calendar routine
perch schedule list|rm|run|log            Manage schedules
perch review add|release                  Create or release media review bundles
perch node add|rm|list|key|ssh            Manage remote Linux worker nodes
perch telemetry <host> [--csv]            Export hardware telemetry history
perch runscripts                          Regenerate agent run.sh launchers
perch web                                 Run the dashboard HTTP/HTTPS server
perch corpus list|play|export|manifest    Inspect opt-in local dictation corpus
perch hw                                  Print current host CPU/RAM/GPU snapshot as JSON
perch --version                           Print version and host architecture
```

## Documentation

- [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) — Crate map, `~/.perch` & auxiliary path layout, SSE/PTY streaming, and runtime model.
- [`docs/SANDBOX.md`](docs/SANDBOX.md) — Declarative `bwrap` sandbox profiles (`~/.perch/sandboxes.json`, [`examples/sandboxes.json`](examples/sandboxes.json)) and exact isolation boundaries.
- [`docs/APPROVALS.md`](docs/APPROVALS.md) — Biometric approval relay protocol (with first-use TOFU enrollment caveat) and [`examples/approval-client.py`](examples/approval-client.py).
- [`docs/STT.md`](docs/STT.md) — Optional local GPU speech-to-text worker protocol, opt-in dictation corpus, and custom jargon rules.
- [`docs/ANDROID.md`](docs/ANDROID.md) — Gradle-free Android companion app build, signing modes, and test suite.
- [`SECURITY.md`](SECURITY.md) — Threat model summary and vulnerability reporting.

## Security Model

- **No built-in authentication:** Anyone who can reach `perch web` can open your terminals. Bind only to `127.0.0.1` or a private tailnet (e.g. Tailscale); `perch install` and `perch web` refuse `0.0.0.0`.
- **Origin & Host guards:** Mutating HTTP routes, WebSockets (`/api/term`, `/api/stt`), and review media enforce same-origin checks and `PERCH_HOSTNAMES` host validation so unrelated browser tabs cannot drive the dashboard.
- **`bwrap` guardrail sandbox (default `none`):** Workers start in `~` inside an empty `$HOME` `tmpfs` plus an allowlist of dev/toolchain paths, configured `workspaceRoots` + `tmp` read-write, restricted `~/.perch` and `~/.pi/agent`, filtered `XDG_RUNTIME_DIR`, and masked `/tmp/tmux-<uid>` with `TMUX`/`TMUX_PANE` unset. Default mode still binds `$XDG_RUNTIME_DIR/bus` and `systemd/`, mounts the rest of `/` read-only (including `/run` sockets), shares `/tmp`, keeps host PID namespace and full network, and mounts dev caches writable — treat `none` as a guardrail against accidental host modification by cooperative agents, not a hardened boundary against hostile code. See [`docs/SANDBOX.md`](docs/SANDBOX.md).
- **Untrusted approval relay (post-enrollment):** After first-use TOFU trust pinning (verify the authority code shown on the phone during enrollment), the Android companion app enforces 17 cryptographic refusal checks (pinned P-256 trust authority, daemon request signatures, RSA-OAEP StrongBox/TEE blob unwrapping, replay protection, and ECDH+HKDF encrypted answers). See [`docs/APPROVALS.md`](docs/APPROVALS.md).
- **Local data & outbound requests:** Dictation audio recording is **off by default** (opt in via `"stt": {"keepAudio": true}` in `~/.perch/settings.json`). The only outbound network requests Perch makes are provider quota probes (`crates/perch-usage`), which run for every provider `pi` is logged in to, reading `pi`'s local OAuth tokens and querying provider quota endpoints (`api.anthropic.com/api/oauth/usage`, `chatgpt.com`, `api.mistral.ai`).

## Configuration (Environment Variables)

> **Setting variables on installed systemd services:** `perch install` persists only host, port, public URL, STT model, and hostnames in `~/.perch/install.json`. To pass any other variable below to the installed `perch-web` or `perch-boss` service, add a systemd user drop-in via `systemctl --user edit perch-web.service` (with `[Service]` / `Environment=KEY=VALUE`) and restart the unit.

| Variable | Default | Purpose |
| --- | --- | --- |
| `PERCH_HOME` | `~/.perch` | Root directory for primary state |
| `PERCH_TELEMETRY_DIR` | `~/data/perch/telemetry` (or `$PERCH_HOME/telemetry`) | Directory for rolling host hardware telemetry JSONL |
| `PERCH_STT_CORPUS_DIR` | `~/data/voice/perch-dictation` (or `$PERCH_HOME/perch-dictation`) | Directory for opt-in local dictation clips (`stt.keepAudio: true`) |
| `PERCH_HOST` | `127.0.0.1` | Bind address for `perch web` |
| `PERCH_PORT` | `4320` | Listen port |
| `PERCH_PUBLIC_URL` | — | External HTTPS URL (e.g. behind `tailscale serve`) |
| `PERCH_WEB_DIST` | auto-detected | Directory containing built WASM assets (`index.html`, `assets/`) |
| `PERCH_DIST_HOST` | `perch` | Host label embedded into `sw.js` and `manifest.webmanifest` by `scripts/build-web.sh` |
| `PERCH_TLS` | auto | Set to `off` for plain HTTP |
| `PERCH_TLS_DOMAIN` | Tailscale DNS | Domain for automatic `tailscale cert` provisioning |
| `PERCH_HOSTNAMES` | auto | Comma-separated allowed HTTP `Host` header values |
| `PERCH_TMUX_SOCKET` | default tmux | Isolated tmux server socket (`tmux -L <name>`) |
| `PERCH_PI_ARGS` | — | Extra CLI flags passed to every `pi` invocation |
| `PERCH_STT_CMD` | auto | Override external speech-to-text worker command |
| `PERCH_STT_MODEL` | `~/.perch/models/fluid-speech-pro-fp16` | Model directory for `stt-worker` |
| `PI_CODING_AGENT_DIR` | `~/.pi/agent` | pi config directory where `extensions/perch.ts` is installed |

## Development & Testing

Build the WASM frontend bundle **first** (several `perch-cli` integration suites serve `target/web-dist`):

```bash
# 1. Build WASM frontend bundle (requires wasm-bindgen-cli 0.2.130 and wasm-opt, or run inside `nix develop`)
./scripts/build-web.sh target/web-dist

# 2. Clippy (zero warnings)
cargo clippy --workspace --all-targets -- -D warnings

# 3. Core + non-systemd, no-pi tests (matches GitHub CI; needs tmux, bubblewrap, openssl)
cargo test --workspace --exclude perch-cli
cargo test -p perch-cli --bins
for t in cache_warming identity_sandbox e2e_recovery e2e_reviews e2e_spend_web e2e_stall e2e_stt e2e_tidy e2e_usage_web e2e_web_smoke web_bind worker_models; do
  cargo test -p perch-cli --test "$t"
done
cargo test --manifest-path crates/perch-ui/Cargo.toml --lib
cargo test --manifest-path crates/perch-viewer/Cargo.toml --lib

# 4. Full workspace test suite (also requires pi and a live systemd user manager)
cargo test --workspace

# 5. Optional STT chunking/cache tests (Python 3.12+ with numpy)
python3 -m unittest discover -s stt-worker/tests
```

On NixOS or with Nix installed, `./scripts/run-tests.sh` re-executes inside `nix develop` and orchestrates the full end-to-end test suite (including optional headless browser tests with `--browser`).

## Credits

The bundled fonts are [JetBrains Mono](https://github.com/JetBrains/JetBrainsMono) (Nerd Font subset) and [Inter](https://github.com/rsms/inter), both licensed under the SIL Open Font License 1.1 (copyright notices in [`web-static/fonts/OFL.txt`](web-static/fonts/OFL.txt)).

## License

MIT — see [LICENSE](LICENSE).
