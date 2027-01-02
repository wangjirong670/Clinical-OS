# Contributing to Clinical-OS

Thank you for your interest in **Clinical-OS**. Before opening an issue or pull request, please read [`AGENTS.md`](AGENTS.md) and [`INVARIANTS.md`](INVARIANTS.md).

## Architectural Bar

All core changes are evaluated against three non-negotiable filters:

1. **No ceiling code**: Do not add keyword routers, intent classifiers, hardcoded symptom trees, or static clinical workflows that depreciate as foundation models improve.
2. **Tools, not soft rules**: Enforce safety and authority boundaries with Rust types and deterministic code (`BranchHandle` vs `MainGate`, `ToolAccess::ReadOnly`, read-only `sources/` and `.mcp.json`), not prompt lectures or workflow locks.
3. **Thin core**: Keep the core runtime specialty-agnostic, UI-agnostic, and free of speculative defensive bloat. Specialty workflows belong in external Plugins (`SKILL.md` + `sources/` + `.mcp.json`), not in the kernel.

## Copyright, AGPL-3.0, and Dual-Licensing CLA

Copyright (C) 2026 wangjirong670.

The Clinical-OS core repository is licensed under the **GNU Affero General Public License v3.0 only (`AGPL-3.0-only`)**, while the copyright holder reserves the right to offer commercial dual licenses for enterprise, hospital, and proprietary integrations (contact: `wangjirong670@gmail.com`).

To preserve dual-licensing capability across the core runtime:

- By submitting a pull request or patch to this repository, you confirm that you have the legal right to contribute the work and agree to grant the copyright holder (`wangjirong670`) a perpetual, worldwide, non-exclusive, irrevocable license to use, redistribute, and relicense your contribution under **both `AGPL-3.0-only` and commercial license terms** (a formal Contributor License Agreement).
- Please include the following acknowledgement in your PR description:
  `I agree to the Clinical-OS Contributor License Terms in CONTRIBUTING.md.`
- Pull requests without explicit agreement to these terms cannot be merged into the core repository.

## Development Checks

```bash
cargo test --locked
```

Please keep commits focused by intent and never commit `.env` files, API keys, copyrighted textbook dumps, or real patient data.
