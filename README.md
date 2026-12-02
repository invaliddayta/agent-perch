# Agent Perch

**One boss, many workers, all [pi](https://pi.dev) — built in Rust + WebAssembly.**

You talk to one boss agent in a phone-first dashboard. The boss spawns sandboxed worker agents across your Linux machine(s), unblocks routine work, tracks spend and milestones, and only surfaces decisions that actually need you.

> Earlier versions stay in git history: v1 tmux browser terminal ([`v0.1.0`](https://github.com/invaliddayta/agent-perch/releases/tag/v0.1.0)) and the retired TypeScript/Bun v2 prototype ([`v0.1.0-ts`](https://github.com/invaliddayta/agent-perch/tree/v0.1.0-ts)).

![The dashboard on a desktop: questions for you, workers with headlines and milestones, the boss chat](docs/desktop.png)

<p align="center">
<img src="docs/phone-boss.png" width="260" alt="The boss chat on a phone">
&nbsp;&nbsp;
<img src="docs/phone-overview.png" width="260" alt="The overview on a phone">
</p>

## Why Perch

- **Boss + workers on `pi`:** One `boss` session orchestrates parallel workers (each in its own `tmux` session). Attach to any terminal from your browser or `tmux`; your input always wins.
- **Single Rust binary + WASM UI:** One `perch` binary runs the CLI, HTTPS dashboard (`perch web`), `pi` extension bridge, and sandbox wrappers. The frontend ships as lean WebAssembly bundles (including an interactive WebGL2 `.glb` 3D viewer).
- **Guardrail sandboxes & OOM isolation:** Workers run in declarative [`bwrap`](docs/SANDBOX.md) sandboxes (`none` by default) and transient `systemd-run --user --scope` units (`OOMPolicy=continue`). Dashboard restarts never kill workers; an OOM kills only the runaway command.
- **Plain files, zero extra LLM calls:** State lives in `~/.perch` as JSON, JSONL, and Markdown. Workers report their own headlines and milestones directly.
- **Multi-machine over Tailscale:** Spawn and monitor workers on secondary Linux nodes over Tailscale + SSH.
- **Schedules & media reviews:** One-off (`perch at`) and recurring (`perch every`) routines, plus visual review cards for images, audio, video, and 3D `.glb` models.
- **Optional add-ons:** End-to-end encrypted biometric approval relay + Gradle-free [Android companion app](docs/ANDROID.md), and a local GPU [speech-to-text worker](docs/STT.md) (audio saving **off** by default).

## Requirements

- **Linux with systemd user manager** (`systemctl --user`, `systemd-run --user --scope`). macOS and WSL without systemd are not supported.
- **tmux** 3.2+ and **bubblewrap (`bwrap`)** with unprivileged user namespaces enabled (on Ubuntu 24.04+, check AppArmor userns settings or set `forceHostIdentity`).
- **[pi](https://pi.dev)** logged into at least one model provider.
- **Build toolchain:** **Nix** (`x86_64-linux` flake with pinned Rust + WASM tools) or **Rust** (edition 2024, `wasm32-unknown-unknown`, `wasm-bindgen-cli 0.2.130`, `wasm-opt`).
- **Optional:** [Tailscale](https://tailscale.com) (phone access, automatic HTTPS, remote nodes) and `nvidia-smi` (GPU telemetry tiles).

## Quickstart

### Option A: Nix (`x86_64-linux`)
```bash
git clone https://github.com/invaliddayta/agent-perch.git ~/agent-perch
cd ~/agent-perch
nix build .#default

# Localhost-only (recommended to start):
./result/bin/perch install --host 127.0.0.1
# Or omit --host to bind your Tailscale IP (see Security below):
# ./result/bin/perch install
```
Keep `./result` (or a Nix GC root) so garbage collection does not remove store paths used by the generated systemd units. `.#default` is host-only; use `nix build .#with-nodes` if you attach remote nodes or want the packaged GPU STT worker. Use `nix develop` for a dev shell.

### Option B: Cargo
```bash
git clone https://github.com/invaliddayta/agent-perch.git ~/agent-perch
cd ~/agent-perch
cargo build --release -p perch-cli
./scripts/build-web.sh target/web-dist

# Run from the repo checkout so systemd units serve target/web-dist:
./target/release/perch install --host 127.0.0.1
```

Optional — keep agents alive after logout and start at boot:
```bash
loginctl enable-linger "$USER"
```

`perch install` writes `~/.pi/agent/extensions/perch.ts` (thin loader for `perch ext-bridge`) plus `perch-web.service` and `perch-boss.service`, then enables and starts them. Flags are saved in `~/.perch/install.json`:
```bash
perch install --host 127.0.0.1 --port 4400
perch install --public-url https://box.example.ts.net/
perch install --dry-run
```

> **Tailscale bind warning:** When Tailscale is running and `--host` is omitted, `perch install` binds your Tailscale IP. Perch has no built-in login, so any tailnet peer allowed by your Tailscale ACLs can open terminals. Pass `--host 127.0.0.1` for localhost-only access.

### Isolated dev server (no live state touched)
```bash
PERCH_HOME=/tmp/perch-dev \
PERCH_TMUX_SOCKET=perch-dev \
PERCH_WEB_DIST="$PWD/target/web-dist" \
PERCH_PORT=4321 \
PERCH_TLS=off \
  ./target/release/perch web
```

## Remote Nodes

Run workers on secondary Linux machines over the same Tailscale tailnet (requires HTTPS on the hub):

1. **Hub build:** Nix hubs must use `nix build .#with-nodes` for any remote node (`.#default` links against the local Nix store). Cargo hubs can serve same-architecture nodes with compatible glibc.
2. **Bootstrap the remote node:**
   ```bash
   curl -fsSL https://your-hub.example.ts.net/node.sh | bash
   ```
   This installs the hub's restricted SSH key and prints the `perch node add` command.
3. **Register & manage from the hub:**
   ```bash
   perch node add <name> <user@tailscale-host>
   perch node list
   perch node ssh <name> '<command>'
   perch node rm <name>
   ```
   Perch syncs binaries into `~/.local/state/perch-rust/current` on the remote host.

## CLI Reference

```text
perch install | uninstall                 Install or remove systemd units & pi extension
perch boss                                Start or resume the boss session
perch status                              One-line status table for every agent
perch say <message>                       Send a chat message to the boss
perch notify <agent> <text>               Deliver an inbox notification to an agent
perch spawn <name> <brief> [--node N]     Spawn a worker from the shell
perch at <when> <target> <msg>            Schedule a one-off message or wake-up
perch every <cal> <target> <msg|--spawn>  Schedule a recurring systemd calendar routine
perch schedule list|rm|run|log            Manage schedules (fired while perch web runs)
perch review add|release                  Create or release media/3D review bundles
perch node add|rm|list|key|ssh            Manage remote Linux worker nodes
perch telemetry <host> [--csv]            Export hardware telemetry history
perch corpus list|play|export|manifest    Inspect opt-in local dictation corpus
perch web | hw | runscripts | --version   Run server, print host snapshot, regen launchers
```
*(Without an external `jobBroker`, run `perch review add` and `perch at`/`every` from your shell or a `host` worker.)*

## Security Model

- **No built-in login:** Bind only to `127.0.0.1` or a private tailnet (`0.0.0.0` is refused). Mutating routes, WebSockets, and review media enforce same-origin and `Host` checks.
- **Guardrail sandbox, not hostile-code isolation:** Default `none` workers run with an empty `$HOME` `tmpfs`, configured `workspaceRoots` + `tmp` read-write, restricted `~/.perch` / `~/.pi/agent`, masked `/tmp/tmux-<uid>`, and unset `TMUX`/`TMUX_PANE`. Host network, PID namespace, `/tmp`, read-only `/`, and `$XDG_RUNTIME_DIR/bus` remain accessible — treat `none` as a guardrail against accidental host changes by cooperative agents. See [`docs/SANDBOX.md`](docs/SANDBOX.md).
- **Approval relay:** After first-use TOFU enrollment (verify the authority code on-device), the Android app enforces pinned P-256 authority checks, RSA-OAEP StrongBox/TEE unwrapping, replay protection, and ECDH+HKDF encrypted responses. See [`docs/APPROVALS.md`](docs/APPROVALS.md).
- **Local data & outbound calls:** Dictation recording is **off by default** (`"stt": {"keepAudio": true}` to opt in). Outbound requests are limited to provider quota checks (`api.anthropic.com/api/oauth/usage`, `chatgpt.com`, `api.mistral.ai`) for providers `pi` is logged into.

## Configuration

`perch install` persists host, port, public URL, STT model, and hostnames in `~/.perch/install.json`. For any other variable below on an installed service, add a drop-in with `systemctl --user edit perch-web.service` (`[Service]` / `Environment=KEY=VALUE`) and restart.

| Variable | Default | Purpose |
| --- | --- | --- |
| `PERCH_HOME` | `~/.perch` | Primary state directory |
| `PERCH_TELEMETRY_DIR` | `~/data/perch/telemetry` | Rolling host hardware telemetry JSONL |
| `PERCH_STT_CORPUS_DIR` | `~/data/voice/perch-dictation` | Opt-in local dictation clips (`stt.keepAudio: true`) |
| `PERCH_HOST` / `PERCH_PORT` | `127.0.0.1` / `4320` | Dashboard bind address and port |
| `PERCH_PUBLIC_URL` | — | External HTTPS URL (e.g. behind `tailscale serve`) |
| `PERCH_WEB_DIST` | auto-detected | Built WASM assets (`index.html`, `assets/`) |
| `PERCH_DIST_HOST` | `perch` | Host label in `sw.js` and `manifest.webmanifest` |
| `PERCH_TLS` / `PERCH_TLS_DOMAIN` | auto / Tailscale DNS | Set `PERCH_TLS=off` for HTTP; override TLS domain |
| `PERCH_HOSTNAMES` | auto | Comma-separated allowed `Host` header values |
| `PERCH_TMUX_SOCKET` | default tmux | Isolated tmux server socket (`tmux -L <name>`) |
| `PERCH_PI_ARGS` | — | Extra CLI flags passed to every `pi` invocation |
| `PERCH_STT_CMD` / `PERCH_STT_MODEL` | auto / `~/.perch/models/fluid-speech-pro-fp16` | External STT command and model directory |
| `PI_CODING_AGENT_DIR` | `~/.pi/agent` | `pi` directory where `extensions/perch.ts` is installed |

## Documentation

- [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) — Crate map, state layout, SSE/PTY streaming, and runtime model
- [`docs/SANDBOX.md`](docs/SANDBOX.md) — Declarative `bwrap` profiles (`~/.perch/sandboxes.json`, [`examples/sandboxes.json`](examples/sandboxes.json))
- [`docs/APPROVALS.md`](docs/APPROVALS.md) — Biometric approval protocol and [`examples/approval-client.py`](examples/approval-client.py)
- [`docs/STT.md`](docs/STT.md) — Local GPU STT worker protocol, dictation corpus, and custom jargon
- [`docs/ANDROID.md`](docs/ANDROID.md) — Gradle-free Android companion app build, signing, and tests
- [`SECURITY.md`](SECURITY.md) — Threat model and vulnerability reporting

## Development & Testing

Build the WASM bundle first (several `perch-cli` tests serve `target/web-dist`):

```bash
./scripts/build-web.sh target/web-dist
cargo clippy --workspace --all-targets -- -D warnings

# CI test subset (needs tmux, bubblewrap, openssl — no systemd or pi)
cargo test --workspace --exclude perch-cli
cargo test -p perch-cli --bins
for t in cache_warming identity_sandbox e2e_recovery e2e_reviews e2e_spend_web e2e_stall e2e_stt e2e_tidy e2e_usage_web e2e_web_smoke web_bind worker_models; do
  cargo test -p perch-cli --test "$t"
done
cargo test --manifest-path crates/perch-ui/Cargo.toml --lib
cargo test --manifest-path crates/perch-viewer/Cargo.toml --lib

# Full workspace suite (also requires pi and a live systemd user manager)
cargo test --workspace

# Optional STT worker tests (Python 3.12+ with numpy)
python3 -m unittest discover -s stt-worker/tests
```

With Nix installed, `./scripts/run-tests.sh` runs inside `nix develop` and executes the full suite (add `--browser` for headless browser tests).

## Credits & License

Bundled fonts: [JetBrains Mono](https://github.com/JetBrains/JetBrainsMono) (Nerd Font subset) and [Inter](https://github.com/rsms/inter), both under the SIL Open Font License 1.1 ([`web-static/fonts/OFL.txt`](web-static/fonts/OFL.txt)).

MIT — see [LICENSE](LICENSE).
