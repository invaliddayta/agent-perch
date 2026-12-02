# Declarative Sandboxing (`bwrap`)

Perch launches workers inside a [bubblewrap (`bwrap`)](https://github.com/containers/bubblewrap) sandbox by default. Every worker is assigned a sandbox profile (its `identity`) when spawned.

## Built-in Profiles

| Profile | Mode | Behavior |
| --- | --- | --- |
| `none` *(default)* | Default (`jobBroker: false`) | Sandboxed via `bwrap`. Starts in `~` inside an empty `$HOME` `tmpfs` (files written outside mounted workspace roots are ephemeral and vanish when the worker exits) plus an allowlist of dev/toolchain paths, mounts configured `workspaceRoots` (default `projects`, `workflows`, `work`) and `tmp` read-write, restricts `~/.perch` and `~/.pi/agent`, filters `$XDG_RUNTIME_DIR`, and masks `/tmp/tmux-<uid>` with `TMUX`/`TMUX_PANE` unset. On remote nodes (`PERCH_NODE=1`), `~/.ssh` is hidden by default. |
| `host` | Direct | Unsandboxed host execution. Use for infrastructure changes, systemd/service administration, or tasks that require unrestricted host access (including `perch review add` and `perch at`/`schedule` when `jobBroker` is not configured). |

### Optional `jobBroker` mode (advanced / external runner)

Perch contains support for an optional `jobBroker` mode (`"jobBroker": true` in `~/.perch/settings.json`) that creates per-worker task workspaces under `~/workflows/<host>/<agent>`, narrows `none` writes to those workspaces + explicit `spawn paths` grants, proxies `perch review add` and self-scheduling (`perch at` / the worker `schedule` tool) from sandboxed workers over `PERCH_JOB_SOCKET`, hides `$XDG_RUNTIME_DIR/bus` and `systemd/`, and runs background jobs through `jobd-wrap`.

That broker requires an external `job` runner at `~/.local/bin/job` (or `PERCH_JOB_RUNNER`) which is **not shipped in this repository**. On a standard install (`jobBroker: false`), `none` workers start in `~` (ephemeral `tmpfs`) with all configured `workspaceRoots` + `tmp` mounted read-write, `spawn` with `paths` is unavailable, and both `perch review add` and self-scheduling (`perch at` / worker `schedule` tool) fail inside sandboxed workers because `~/.perch` is read-only — run those from a `host` worker or directly from your shell.

## Custom Profiles (`~/.perch/sandboxes.json`)

You can configure `workspaceRoots` and define additional named profiles in `~/.perch/sandboxes.json`. See [`examples/sandboxes.json`](../examples/sandboxes.json) for a working template.

```json
{
  "workspaceRoots": ["projects", "workflows", "work"],
  "profiles": {
    "deploy": {
      "description": "Scoped release/deploy worker with explicit CLI allowlist.",
      "bins": ["perch", "gh", "kubectl", "helm"],
      "skills": ["repo-audit"],
      "roBinds": [".config/gh", ".kube"],
      "rwBinds": ["projects", ".cache/helm"],
      "runtimeBinds": [
        { "from": "my-broker/worker.sock", "to": "my-broker/worker.sock", "ro": false }
      ],
      "hideSshOnNodes": true,
      "env": {
        "PERCH_SANDBOX_PROFILE": "deploy"
      },
      "unsetEnv": ["AWS_SECRET_ACCESS_KEY"]
    }
  }
}
```

### Schema Reference

- **`workspaceRoots`** (`string[]`, default `["projects", "workflows", "work"]`): Top-level directories under `$HOME` mounted read-write (alongside `~/tmp`) by the built-in `none` profile. Change this if your repositories live under e.g. `["code", "src"]`.
- **`profiles.<name>`**: Profile names must be lowercase ASCII (`[a-z0-9][a-z0-9_-]{0,31}`). `"host"` cannot be overridden.
  - **Important about `profiles.none`:** Defining `"none"` under `profiles` **replaces** the built-in `none` profile completely (it does not merge with defaults). If you override `"none"`, include `rwBinds` (for example `["projects", "workflows", "work", "tmp"]`) or workers will have no writable code directories. Leave `"none"` omitted if you only want to customize `workspaceRoots` (as in `examples/sandboxes.json`).
  - **`description`**: Shown to the boss in the `spawn` tool prompt so it can pick the right profile.
  - **`roBinds` / `rwBinds`**: Paths relative to `$HOME` mounted read-only or read-write inside the sandbox. Absolute paths and `..` traversal components are rejected.
  - **`bins`** (`string[] | null`): When omitted/`null`, `~/.local/bin` is bound read-only as-is. When set to a list, Perch stages a read-only view containing *only* those named binaries from `~/.local/bin` (atomic staging under `$XDG_RUNTIME_DIR/perch-sandbox/` with advisory `flock`).
  - **`skills`** (`string[] | null`): When omitted/`null`, `~/.pi/agent/skills` is bound read-only as-is. When set to a list, Perch stages only the listed skill directories, resolving symlink targets so skills stored elsewhere remain readable.
  - **`runtimeBinds`**: Array of `{ "from", "to?", "ro?" }` paths relative to `$XDG_RUNTIME_DIR` to expose scoped host sockets (such as a credential or action broker) inside the sandbox without exposing the full runtime directory.
  - **`wayland`** (`bool`, default `false`): Forward Wayland compositor sockets from `$XDG_RUNTIME_DIR` into the sandbox.
  - **`hideSsh`** (`bool`, default `false`): Always omit `~/.ssh` inside the sandbox.
  - **`hideSshOnNodes`** (`bool | null`): Omit `~/.ssh` when `PERCH_NODE=1` (defaults to `true` for `none`, `false` for custom profiles unless set).
  - **`env`** (`map<string, string>`): Environment variables injected inside the sandbox. `$HOME` and `$XDG_RUNTIME_DIR` placeholders are expanded.
  - **`unsetEnv`** (`string[]`): Environment variables stripped from the sandboxed process before applying `env`.

## What This Sandbox Does and Does Not Protect

The default `none` profile is a **guardrail against accidental host modification by cooperative agents**. It is **not** a hardened containment boundary against hostile code or a strongly prompt-injected agent.

### What is isolated

- **Empty `$HOME` `tmpfs` with an explicit allowlist:** Unrelated files and dotfiles in `$HOME` are not mounted inside the sandbox. Note that default workers start in `~` inside this `tmpfs`, so files written directly under `~` (outside a mounted `workspaceRoots` or `rwBinds` directory) disappear when the worker ends.
- **Restricted `~/.perch`:** Mounted as a read-only whitelisted `tmpfs` (`RULES.md`, `settings.json`, `models.json`, `install.json`, `app/`, `files/`, `media/`). `tls/`, `vault/`, `node/`, `approvals/`, `sandboxes.json`, `chat.jsonl`, and sibling `agents/*` are hidden. Only `agents/<self>/` (with `run.sh`, `brief.md`, and `bash-env.sh` remounted read-only) and `agents/boss/inbox/` are writable.
- **Restricted `~/.pi/agent` (and `PI_CODING_AGENT_DIR`):** Config, extensions, prompts, and skills are read-only; only `sessions/`, `pi-subagents/`, and `auth.json` are writable.
- **Filtered `$XDG_RUNTIME_DIR`:** Starts as an empty `tmpfs` so unrelated runtime sockets are hidden; only allowlisted entries (`agent-browser`, explicit `runtimeBinds`, optional `wayland`, plus `bus`/`systemd`/`gpu-claims` in default mode — see limits below) are mounted.
- **Host tmux socket masked:** `/tmp/tmux-<uid>` (and `$TMUX_TMPDIR/tmux-<uid>` if set) is overmounted last with an empty read-only `tmpfs`, and `TMUX` / `TMUX_PANE` are unset so a sandboxed worker has no direct access to the tmux socket.
- **Tamper-resistant staging & path validation:** Filtered `bins` and `skills` live under `$XDG_RUNTIME_DIR/perch-sandbox/` (mounted read-only), and profile names / bind paths reject `..`, leading `/`, and NUL bytes.

### What is NOT isolated (known limits)

- **Session D-Bus and the systemd user manager (default mode):** In default (`jobBroker: false`) mode, `$XDG_RUNTIME_DIR/bus` and `$XDG_RUNTIME_DIR/systemd` are bound read-write into the sandbox; a process that reaches them can ask the user manager to start commands outside the sandbox. Only `jobBroker` mode hides them.
- **The rest of the host filesystem is visible read-only:** Everything outside `$HOME` and `$XDG_RUNTIME_DIR` (via `--ro-bind / /`, including `/etc`, other mounts, and system sockets under `/run` such as Docker or the system D-Bus socket) is visible and governed only by normal file permissions (a read-only bind does not prevent connecting to a Unix socket).
- **Shared read-write `/tmp`:** Host `/tmp` is bind-mounted directly for tool interoperability (apart from the masked `/tmp/tmux-<uid>` directory).
- **Host PID namespace and `/proc`:** `bwrap` does not pass `--unshare-pid`, so workers can inspect host processes.
- **No `--new-session` and no seccomp filter:** Syscall filtering and terminal session isolation (against TIOCSTI-class terminal injection) are not applied.
- **Full host network access.**
- **Writable dev/toolchain caches:** `~/.cargo`, `~/.rustup`, `~/.npm`, `~/.bun`, `~/.cache`, `~/.local/share/uv`, `~/.local/share/nix`, `~/.local/state/nix`, `~/.local/state/gh`, and similar build caches are mounted read-write so builds work. Artifacts or binaries placed there may later be executed unsandboxed on the host.
- **Readable git/SSH configuration on the main host:** `~/.gitconfig`, `~/.config/git`, `~/.config/gh`, and (on the main host unless `hideSsh: true`) `~/.ssh` are mounted read-only. Set `"hideSsh": true` in a custom profile if you do not want workers to read SSH keys.
- **Writable `~/.pi/agent/auth.json`:** Needed so `pi` can refresh expiring OAuth tokens.
- **Inherited environment variables:** The parent process environment is inherited unless variables are listed in `unsetEnv` (apart from `TMUX` and `TMUX_PANE`, which are always unset).
