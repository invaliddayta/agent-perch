# Declarative Sandboxing (`bwrap`)

Perch isolates workers by default using [bubblewrap (`bwrap`)](https://github.com/containers/bubblewrap). Every worker is assigned a sandbox profile (its `identity`) when spawned.

## Built-in Profiles

| Profile | Isolation | Use case |
| --- | --- | --- |
| `none` *(default)* | Sandboxed via `bwrap`. Read-only `$HOME` overlay, writable only inside the worker's assigned workspace and temporary directories. On remote nodes (`PERCH_NODE=1`), `~/.ssh` is hidden by default. | General coding, tests, builds, refactoring, and research tasks. |
| `host` | Unsandboxed (direct host execution). | Infrastructure changes, systemd/service administration, or tasks that legitimately require unrestricted host access. |

## Custom Profiles (`~/.perch/sandboxes.json`)

You can define additional named profiles—or customize `none` and allowed workspace roots—by creating `~/.perch/sandboxes.json`. See [`examples/sandboxes.json`](../examples/sandboxes.json) for a complete template.

```json
{
  "workspaceRoots": ["projects", "workflows", "work"],
  "profiles": {
    "deploy": {
      "description": "Scoped release/deploy worker with explicit CLI allowlist.",
      "bins": ["perch", "gh", "kubectl", "helm"],
      "skills": ["worker-closeout"],
      "roBinds": [".config/gh", ".kube"],
      "rwBinds": [".cache/helm"],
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

- **`workspaceRoots`** (`string[]`, default `["projects", "workflows", "work"]`): Top-level directories under `$HOME` where `none` workers may receive scoped read-write workspace mounts.
- **`profiles.<name>`**: Profile names must be lowercase ASCII (`[a-z0-9][a-z0-9_-]{0,31}`). Defining `"none"` extends/overrides the default sandbox. `"host"` cannot be overridden.
  - **`description`**: Shown to the boss in the `spawn` tool prompt so it can pick the right profile.
  - **`roBinds` / `rwBinds`**: Paths relative to `$HOME` mounted read-only or read-write inside the sandbox. Absolute paths and `..` traversal components are rejected.
  - **`bins`** (`string[] | null`): When omitted/`null`, `~/.local/bin` is bound read-only as-is. When set to a list, Perch stages a read-only view containing *only* those named binaries from `~/.local/bin` (via atomic staging with `flock`).
  - **`skills`** (`string[] | null`): When omitted/`null`, `~/.pi/agent/skills` is bound read-only as-is. When set to a list, Perch stages only the listed skill directories, resolving symlink targets so skills stored elsewhere remain readable.
  - **`runtimeBinds`**: Array of `{ "from", "to?", "ro?" }` paths relative to `$XDG_RUNTIME_DIR` to expose scoped host sockets (such as a credential or action broker) inside the sandbox without exposing the full runtime directory.
  - **`wayland`** (`bool`, default `false`): Forward Wayland compositor sockets from `$XDG_RUNTIME_DIR` into the sandbox.
  - **`hideSsh`** (`bool`, default `false`): Always replace `~/.ssh` with an empty `tmpfs` inside the sandbox.
  - **`hideSshOnNodes`** (`bool | null`): Replace `~/.ssh` with an empty `tmpfs` when `PERCH_NODE=1` (defaults to `true` for `none`, `false` for custom profiles unless set).
  - **`env`** (`map<string, string>`): Environment variables injected inside the sandbox. `$HOME` and `$XDG_RUNTIME_DIR` placeholders are expanded.
  - **`unsetEnv`** (`string[]`): Environment variables stripped from the sandboxed process before applying `env`.

## Security Properties

- **Tamper-resistant staging:** Filtered `bins` and `skills` staging directories live under `$XDG_RUNTIME_DIR/perch-sandbox/` (outside the worker's writable paths), are protected by advisory `flock`, and are mounted read-only inside `bwrap`.
- **Per-worker isolation:** Each sandboxed worker gets an isolated `XDG_RUNTIME_DIR` (with only declared `runtimeBinds`), read-only `$HOME` outside its assigned workspace and declared `rwBinds`, and read-only access to `~/.perch` except its own agent directory (`~/.perch/agents/<name>`, with immutable `run.sh`/`brief.md`/`bash-env.sh`) and `~/.perch/agents/boss/inbox`. Host `/tmp` is bound directly for standard tool interoperability.
- **Path validation:** Profile names, relative bind paths, and runtime bind paths reject `..`, leading `/`, and NUL bytes at load time.
- **Background jobs (`jobd-wrap` / `job-sandbox`):** Long-running background jobs spawned by a sandboxed worker inherit the worker's sandbox profile so background commands cannot escape the worker's filesystem/tool boundary.
