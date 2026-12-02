# Architecture

Agent Perch is a Rust workspace that compiles into a single CLI/daemon binary (`perch`), four WebAssembly frontend bundles served by `perch web`, a thin TypeScript extension loader (`pi-ext/perch.ts`) for [pi](https://pi.dev), and an optional JNI engine (`libperch_android.so`) for the companion Android app.

## Crate Map

### Native Workspace (`Cargo.toml`)

| Crate | Purpose |
| --- | --- |
| `perch-types` | Pure wire and on-disk data models (`Status`, `Msg`, `Question`, `Review`, `Schedule`, `Approval`, `SandboxConfig`). Zero OS dependencies; compiles on Linux, Android, and `wasm32`. |
| `perch-core` | Core state store (`~/.perch`), atomic file I/O, tmux wrapper, systemd-scope launcher (`run.sh`), dead-agent recovery, cron/one-off schedules, media reviews, remote node SSH/rsync protocol, and declarative `bwrap` sandboxing (`identity.rs`, `workspace.rs`, `jobd.rs`). |
| `perch-bridge` | NDJSON stdio bridge invoked by `pi-ext/perch.ts`. Implements all boss/worker tool logic (`spawn`, `tell`, `ask_boss`, `report`, `schedule`, `review`), prompt assembly, and model reloading. |
| `perch-web` | Axum HTTP/1.1 + rustls TLS server, SSE state/delta fanout (`/api/events`), push notification stream (`/api/push`), PTY WebSocket multiplexer (`/api/term`), media/file endpoints, STT WebSocket bridge (`/api/stt`), and approval relay routes. |
| `perch-approvals` | End-to-end encrypted approval relay store: phone key registration, P-256 trust document verification, sealed entry blob storage, idempotent request queue, long-poll notifications, and lease tracking. |
| `perch-spend` | Incremental JSONL parser over pi session transcripts for per-worker and daily token/USD spend + sparklines. |
| `perch-usage` | Provider quota/rate-limit probes (Claude, ChatGPT, Mistral Vibe) with cache and local-time reset formatting. |
| `perch-hw` | Linux `/proc` + `nvidia-smi` hardware telemetry (CPU, RAM, swap, GPU utilization, VRAM) and rolling JSONL telemetry history. |
| `perch-stt` | Optional speech-to-text broker managing an external STT worker subprocess, jargon post-processing, and opt-in local dictation corpus storage. |
| `perch-glb` | Pure-Rust glTF 2.0 / GLB validator and metadata inspector for 3D media reviews. |
| `perch-cli` | Single `perch` binary unifying user commands, `perch web`, `perch ext-bridge`, `perch stt-worker`, remote node subcommands, and sandbox wrappers. |
| `perch-android` | Rust JNI engine (`libperch_android.so`) powering the Android companion app: rustls HTTP/SSE client, trust/blob/request verification, ECDH/HKDF/AES-GCM sealing, notification specs, self-updater, and Android share-target staging. |

### WebAssembly Frontend (`crates/perch-ui`, `crates/perch-viewer`)

Excluded from the default host workspace and compiled to `wasm32-unknown-unknown` by `scripts/build-web.sh`:

| Crate | Bundle | Purpose |
| --- | --- | --- |
| `perch-ui` | `assets/perch_ui.js` + `.wasm` | Main dashboard shell, boss chat, worker cards, timeline, questions, approvals, reviews, schedules, and Markdown renderer. |
| `perch-term` | `assets/perch_term.js` + `.wasm` | Interactive terminal view (`/api/term` WebSocket, mobile keybar, line composer). |
| `perch-settings` | `assets/perch_settings.js` + `.wasm` | Settings panel (models, thinking levels, guidance, remote nodes, schedules, preferences). |
| `perch-viewer` | `assets/perch_viewer.js` + `.wasm` | Lazy-loaded WebGL2 PBR viewer for `.glb` 3D models in media reviews. |

## Data Layout (`~/.perch`)

Primary state is stored as plain JSON, JSONL, and Markdown files under `PERCH_HOME` (default `~/.perch`):

```text
~/.perch/
├── settings.json           # user name, models, thinking levels, stt/telemetry options
├── guidance.md             # boss instructions for when to ask the user
├── sandboxes.json          # optional declarative bwrap sandbox profiles & workspaceRoots
├── chat.jsonl              # boss <-> user conversation log
├── install.json            # remembered install flags (host, port, publicUrl)
├── agents/<name>/
│   ├── brief.md            # task brief written by boss
│   ├── status.json         # state, headline, milestones, identity, node, pid
│   ├── events.jsonl        # state/milestone history for timeline
│   ├── inbox/              # atomic message files (picked up by agent)
│   ├── session/            # pi session JSONL files
│   └── run.sh              # generated systemd-scope launcher
├── questions/<id>.json     # open/answered questions pinned in UI
├── reviews/<id>/           # visual/media review bundles (images, video, audio, GLB)
├── schedule.json           # one-off and recurring schedules fired by perch web's schedule loop
├── approvals/<id>.json     # end-to-end encrypted approval requests & answers
├── vault/                  # phone.json, trust.json, blobs.json
├── nodes.json              # registered remote nodes
├── node/                   # remote node SSH keypair
└── tls/                    # auto-renewed Tailscale HTTPS certificate
```

Additional default paths when `PERCH_HOME` is the default `~/.perch`:
- **Host telemetry history:** `~/data/perch/telemetry/` (override with `PERCH_TELEMETRY_DIR`, or disable via `{"telemetry":{"keep":false}}` in `settings.json`; under any custom `PERCH_HOME`, stays inside `$PERCH_HOME/telemetry`).
- **Opt-in dictation corpus (off by default):** `~/data/voice/perch-dictation/` when `{"stt":{"keepAudio":true}}` is set in `settings.json` (override with `PERCH_STT_CORPUS_DIR`; under a custom `PERCH_HOME`, stays inside `$PERCH_HOME/perch-dictation`).
- **Task workspaces (optional `jobBroker` mode only):** `~/workflows/<hostname>/<agent>` when `"jobBroker": true` is enabled; in default (`jobBroker: false`) mode, workers start in `~` inside the sandbox's ephemeral `tmpfs`.
- **Remote node runtime symlink:** `~/.local/state/perch-rust/current` on deployed remote nodes.

## Runtime Architecture

1. **Extension bridge:** `pi-ext/perch.ts` spawns `perch ext-bridge` over stdio. All state transitions, prompt formatting, tool schemas, and inbox polling happen in Rust (`perch-bridge`), keeping the pi extension thin and dependency-free.
2. **Process isolation:** Each agent runs inside its own tmux session and transient `systemd-run --user --scope` with `OOMPolicy=continue`. Restarting `perch-web` or `perch-boss` never kills running workers; an OOM in a worker subprocess kills only that subprocess.
3. **Dashboard streaming:** `perch-web` polls file mtimes and pushes compact SSE snapshots and JSON deltas over `/api/events`. Browser terminals connect to `/api/term` and attach to grouped tmux viewer sessions so mobile and desktop viewports never resize each other.
4. **Remote nodes:** The boss can spawn workers on secondary Linux machines registered via `perch node add` or `/node.sh`. Both hub and node must be on the same Tailscale tailnet (`/node.sh` is served over HTTPS only). The hub communicates over a dedicated Ed25519 SSH key and restricted `perch remote <op>` commands. Remote nodes need a statically linked `perch`. With a Nix-built hub, build `nix build .#with-nodes` for any node, whatever its architecture: the lean `.#default` binary is linked against the Nix store and does not start on a machine without the same store paths. A Cargo-built hub can serve same-architecture nodes that have a compatible glibc.
