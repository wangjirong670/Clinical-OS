# Security Policy

## Supported Versions

| Version | Supported |
|---|---|
| `1.2.x` | Yes |
| `< 1.2.0` | No |

> **Upstream Kernel Scope**: Clinical-OS `v1.2.x` embeds the pure-Rust [**`LuoYin`**](https://github.com/wangjirong670/LuoYin) kernel (`v0.1.2+`). Security issues affecting core ledger isolation, verification gates, or runtime sandboxing may be reported privately here or via the upstream [`LuoYin`](https://github.com/wangjirong670/LuoYin/security/advisories/new) repository; we coordinate fixes across both repositories.

## Critical Invariant Scope

We treat any vulnerability that compromises Clinical-OS's core safety boundaries as high severity, including:

- **Main ledger isolation bypass**: Any path allowing an AI agent tool to write directly to `refs/heads/main` without passing through human-invoked `MainGate`.
- **Verification gate bypass (fail-open)**: Any path allowing a deterministic `FAIL` (HTTP `422`) or stale/tampered source `UNVERIFIED` (HTTP `428`) state to silently pass as `PASS` or merge without explicit acknowledgement.
- **Read-only source & MCP boundary tampering**: Any tool path enabling model writes to mounted `sources/` directories or `.mcp.json`, allowing a read-only `subagent` to invoke write tools, or allowing external MCP outputs to pass as `verify_quote` 🟢 `PASS`.
- **Secret / credential leakage**: Unintended leakage of API keys or `.env` values into terminal history, case Git repositories, or out-of-repo transcripts.

## Reporting a Vulnerability

**Please do NOT open a public GitHub Issue for security vulnerabilities.**

Instead, please report privately via **GitHub Private Vulnerability Reporting** under the repository's **Security -> Advisories -> Report a vulnerability** tab:
https://github.com/wangjirong670/Clinical-OS/security/advisories/new

If you cannot use GitHub Private Vulnerability Reporting, you may also send a private report directly to **`wangjirong670@gmail.com`** with `[SECURITY] Clinical-OS` in the subject line.

### Response Commitment
- **Initial acknowledgement**: Within **72 hours** of receiving a report.
- **Triage & fix target**: Critical invariant bypasses or credential leaks are prioritized for immediate patch and advisory release.
- **Coordinated disclosure**: We will coordinate credit (if desired) and release timing with the reporter before public disclosure.

## Patient Data & Clinical Safety Notice

- **Never include real patient data (PHI / PII)** in bug reports, screenshots, logs, or security advisories. Always reproduce issues using synthetic fixtures (such as `examples/demo-guideline/`).
- Clinical-OS is an **open-source research runtime**, not a registered medical device. For clinical usage boundaries, see the Medical & Research Disclaimer in [`README.md`](README.md).
