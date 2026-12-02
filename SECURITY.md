# Security Policy

## Threat Model Summary

Agent Perch is designed for single-user self-hosting on private Linux machines:

- **No built-in dashboard authentication:** `perch web` grants interactive terminal access to anyone who can reach it. Bind to `127.0.0.1` or a private tailnet with strict ACLs; `perch install` and `perch web` refuse wildcard binds (`0.0.0.0` / `::`).
- **Guardrail worker sandboxing:** The default `bwrap` `none` profile is a guardrail against accidental host modification by cooperative agents, not a hardened boundary against hostile or prompt-injected code. See [`docs/SANDBOX.md`](docs/SANDBOX.md) for the exact mount and isolation boundaries.
- **Biometric approval relay:** Once the Android companion app pins your trust authority key (verify the authority code displayed on the phone during first-use TOFU enrollment), the Perch server is treated as an untrusted relay. See [`docs/APPROVALS.md`](docs/APPROVALS.md).

## Reporting a Vulnerability

Please do **not** open a public GitHub issue for security vulnerabilities.

Instead, report vulnerabilities privately via **GitHub Security Advisories** ("Report a vulnerability" in the repository's Security tab) with:
- A clear description of the issue and affected component (`perch-web`, `perch-core`, `perch-android`, etc.).
- Minimal reproduction steps or proof of concept.
- Any suggested mitigation.
