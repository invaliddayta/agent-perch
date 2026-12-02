# Agent Perch

**One boss, many workers, all [pi](https://pi.dev) — built in Rust + WebAssembly.** You talk to the boss; the boss orchestrates sandboxed workers across your Linux machine(s) and escalates only decisions you need to make.

> Earlier TypeScript/Bun v2 and v1 releases live in git history (v1 tag: [`v0.1.0`](https://github.com/invaliddayta/agent-perch/releases/tag/v0.1.0)).

Perch turns [pi](https://pi.dev) into a small autonomous engineering team on your own Linux machine(s). The boss runs in tmux session `boss`, spawns workers in isolated `bwrap` sandboxes and systemd scopes, answers their routine questions, tracks spend and milestones, schedules recurring routines, and surfaces visual/3D media reviews and optional biometric approval requests in a fast phone-first dashboard.

![The dashboard on a desktop: questions for you, workers with headlines and milestones, the boss chat](docs/desktop.png)

<p align="center">
<img src="docs/phone-boss.png" width="260" alt="The boss chat on a phone">
&nbsp;&nbsp;
<img src="docs/phone-overview.png" width="260" alt="The overview on a phone">
</p>

## Highlights

- **Single Rust binary + WASM frontend:** One `perch` binary handles the CLI, Axum/rustls dashboard server (`perch web`), pi extension stdio bridge (`perch ext-bridge`), remote node commands, and sandbox wrappers. The UI is compiled to four lean WebAssembly modules (`perch-ui`, `perch-term`, `perch-settings`, and a lazy WebGL2 `perch-viewer` for `.glb` 3D models).
- **Boss & sandboxed workers:** Workers run inside declarative [bubblewrap (`bwrap`)](docs/SANDBOX.md) sandboxes by default (`none`), with optional `host` execution or custom profiles defined in `~/.perch/sandboxes.json`.
- **Resilient process isolation:** Every agent runs in its own tmux session and transient `systemd-run --user --scope` with `OOMPolicy=continue`. Restarting the dashboard never kills workers; an OOM inside a worker command kills only that command.
- **Plain files, no database:** Everything lives in `~/.perch` as JSON, JSONL, and Markdown. Zero extra LLM calls — headlines and milestones are reported directly by the agents.
- **Remote nodes:** Spawn and monitor workers on secondary Linux machines over SSH (`perch node add` or `/node.sh`).
- **Scheduled routines & visual reviews:** One-off (`perch at`) and recurring (`perch every`) systemd user timers, plus rich media review bundles (images, audio, video, and interactive WebGL2 `.glb` 3D models).
- **Optional biometric approval relay & Android app:** End-to-end signed and encrypted approval relay ([protocol docs](docs/APPROVALS.md), [reference client](examples/approval-client.py)) paired with a Gradle-free Rust+Java [Android companion app](docs/ANDROID.md).
- **Optional local GPU speech-to-text:** Pluggable stdin/stdout STT worker protocol ([STT docs](docs/STT.md)) with an included tinygrad Parakeet FP16 worker and customizable `~/.perch/stt-jargon.json` vocabulary.

## Requirements

- **Linux with systemd user manager** (`systemctl --user` and `systemd-run --user --scope`). macOS and WSL without systemd are not supported.
- **tmux** 3.2+
- **bubblewrap (`bwrap`)** for worker sandboxing
- **[pi](https://pi.dev)** coding agent logged into your model provider(s)
- **Build toolchain:** either **Nix** (`flake.nix` pins Rust, `wasm32-unknown-unknown`, `wasm-bindgen-cli`, `binaryen`) or **Rust** (edition 2024, `wasm32-unknown-unknown` target, `wasm-bindgen-cli`, `wasm-opt`)
- **Optional:** [Tailscale](https://tailscale.com) for private phone access + automatic HTTPS certificates; `nvidia-smi` for GPU telemetry tiles.

## Quickstart

### Build with Nix
```bash
git clone https://github.com/invaliddayta/agent-perch.git ~/agent-perch
cd ~/agent-perch
nix build .#perch .#web-dist
# Or enter the dev shell:
nix develop
```

### Build with Cargo
```bash
cargo build --release -p perch-cli
./scripts/build-web.sh target/web-dist
```

### Install systemd user services
```bash
PERCH_WEB_DIST="$PWD/target/web-dist" ./target/release/perch install
# Optional: keep agents running when logged out and start at boot
loginctl enable-linger "$USER"
```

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
perch corpus list|play|export|manifest    Inspect optional local dictation corpus
perch hw                                  Print current host CPU/RAM/GPU snapshot as JSON
perch --version                           Print version and host architecture
```

## Documentation

- [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) — Crate map, `~/.perch` layout, SSE/PTY streaming, and runtime model.
- [`docs/SANDBOX.md`](docs/SANDBOX.md) — Declarative `bwrap` sandbox profiles (`~/.perch/sandboxes.json`, [`examples/sandboxes.json`](examples/sandboxes.json)).
- [`docs/APPROVALS.md`](docs/APPROVALS.md) — Zero-trust biometric approval relay protocol and [`examples/approval-client.py`](examples/approval-client.py).
- [`docs/STT.md`](docs/STT.md) — Optional local GPU speech-to-text worker protocol and custom jargon rules.
- [`docs/ANDROID.md`](docs/ANDROID.md) — Gradle-free Android companion app build, signing modes, and test suite.

## Security Model

- **No built-in authentication:** Anyone who can reach `perch web` can open your terminals. Bind only to `127.0.0.1` or a private tailnet (e.g. Tailscale); `perch install` refuses `0.0.0.0`.
- **Origin & Host guards:** Mutating HTTP routes, WebSockets (`/api/term`, `/api/stt`), and review media enforce same-origin checks and `PERCH_HOSTNAMES` host validation so unrelated browser tabs cannot drive the dashboard.
- **Sandboxed by default:** Workers launch under `none` (`bwrap` read-only `$HOME`, scoped workspace writes, restricted `~/.perch`, and isolated `XDG_RUNTIME_DIR`, while sharing `/tmp`) unless explicitly spawned with `host` or a custom profile.
- **Untrusted approval relay:** Even if the Perch server is compromised, the Android companion app enforces 17 cryptographic refusal checks (pinned P-256 trust authority, daemon request signatures, RSA-OAEP StrongBox/TEE blob unwrapping, replay protection, and ECDH+HKDF encrypted answers).

## Configuration (Environment Variables)

| Variable | Default | Purpose |
| --- | --- | --- |
| `PERCH_HOME` | `~/.perch` | Root directory for all state |
| `PERCH_HOST` | `127.0.0.1` | Bind address for `perch web` |
| `PERCH_PORT` | `4320` | Listen port |
| `PERCH_PUBLIC_URL` | — | External HTTPS URL (e.g. behind `tailscale serve`) |
| `PERCH_WEB_DIST` | auto-detected | Directory containing built WASM assets (`index.html`, `assets/`) |
| `PERCH_TLS` | auto | Set to `off` for plain HTTP |
| `PERCH_TLS_DOMAIN` | Tailscale DNS | Domain for automatic `tailscale cert` provisioning |
| `PERCH_HOSTNAMES` | auto | Comma-separated allowed HTTP `Host` header values |
| `PERCH_TMUX_SOCKET` | default tmux | Isolated tmux server socket (`tmux -L <name>`) |
| `PERCH_PI_ARGS` | — | Extra CLI flags passed to every `pi` invocation |
| `PERCH_STT_CMD` | auto | Override external speech-to-text worker command |
| `PERCH_STT_MODEL` | `~/.perch/models/fluid-speech-pro-fp16` | Model directory for `stt-worker` |
| `PI_CODING_AGENT_DIR` | `~/.pi/agent` | pi config directory where `extensions/perch.ts` is installed |

## Development & Testing

```bash
# Clippy (zero warnings)
cargo clippy --workspace --all-targets -- -D warnings

# Full Rust unit + integration test suite (including 17 lying-relay approval tests)
cargo test --workspace

# WASM UI unit tests + release WASM bundle build
cargo test --manifest-path crates/perch-ui/Cargo.toml
./scripts/build-web.sh target/web-dist

# Optional STT chunking/cache tests
python3 -m unittest discover -s stt-worker/tests
```

## Credits

The bundled terminal font is a subset of [JetBrains Mono](https://github.com/JetBrains/JetBrainsMono) (Nerd Font build, SIL Open Font License).

## License

MIT — see [LICENSE](LICENSE).
