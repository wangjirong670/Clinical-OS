# Changelog

All notable changes to **Clinical-OS** are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed
- Clarified UI-agnostic core positioning across documentation: the pure-Rust kernel and HTTP/SSE JSON API are fixed core invariants, while the clinician-facing frontend form (CLI / GUI / multi-client) remains open and decoupled; the bundled CLI is explicitly positioned as a lightweight Reference CLI.
- Replaced the terminal-styled demo graphic in README with a clean UI-agnostic conceptual flow schematic (`docs/assets/red-light-gate-diagram.png`) matching the real `examples/demo-guideline/analgesia_demo.md` red-light `HTTP 422` / `CLI Exit 3` hard block.
- Standardized remaining internal CLI labels, plugin metadata comments, and tool descriptions to neutral open-specification terminology.

## [0.4.1] - 2026-12-17

### Added
- Standardized academic citation metadata in [`CITATION.cff`](CITATION.cff) and permanent Zenodo archival DOI (`10.5281/zenodo.25309305` / `v0.4.1`: `10.5281/zenodo.25309306`).
- Automated GitHub Actions release pipeline (`.github/workflows/release.yml`) producing zero-install single binaries (`linux-x86_64` and `windows-x86_64`) with `SHA256` checksums.
- Zero-copyright synthetic reference fixture (`examples/demo-guideline/analgesia_demo.md`) for 60-second hands-on testing of verbatim `verify_quote` and TOCTOU `sha256` detection.
- Cross-platform GitHub Actions CI (`ubuntu-latest` + `windows-latest` running `cargo test --locked`).
- Security disclosure policy (`SECURITY.md`) and version changelog (`CHANGELOG.md`).

## [0.4.0] - 2026-12-17

### Added
- **Initial public open-source release under `AGPL-3.0-only`** (`~28k LOC` pure Rust, zero frontend build chain, zero external `git` CLI dependency).
- **Immutable Clinical Git Ledger (`gix`)**: Type-level isolation between `BranchHandle` (100% open working branches for AI tools) and `MainGate` (human-only dual-parent merges into append-only `refs/heads/main` with `gix` CAS locks).
- **Deterministic Three-Light Verification Gate**: Live-disk `sha256` verbatim quote verification (`verify_quote`), deterministic arithmetic (`calc`), and calendar time-window checks (`date_diff`); hard-blocking 🔴 `FAIL` (HTTP `422`), never-fail-open 🟡 `UNVERIFIED` (HTTP `428`), and `refs/notes/clinical-verify` storage with zero clinical note pollution.
- **Human Confirm · Record & Accounting Trichotomy**: `visit`, `estimate-change`, and immutable red-ink `correction` (`Corrects-Commit` verified against `main` first-parent lineage), with separated `Occurred-At` and posting timestamps.
- **Three Standard Upstream LLM Protocols**: `openai-chat`, `openai-responses` (with `prompt_cache_key`), `anthropic-messages` (with stable `cache_control: ephemeral` breakpoints), plus deterministic offline `mock`.
- **Prompt Cache Discipline & Long-Horizon Loop**: Immutable static prefix, out-of-repo append-only JSONL transcripts, explicit `/compact` derived-view folding, bounded pagination on read tools, and exact `case_edit` replacements.
- **Specialty-Agnostic Standard Plugins**: `.claude-plugin/plugin.json`, progressive-disclosure `skills/<name>/SKILL.md`, read-only `sources/` (`plugin:<name>/<rel_path>`), built-in `builtin:plugin-author` meta-skill with type-level `sources/` write protection, and optional human-only `CLINICIAN.md`.
- **Out-of-Repo Multimodal Attachments**: Lightweight pointer storage (zero base64 in JSONL, zero case-repo copies) with strict observation-only boundary (images never grant 🟢 `PASS`).
- **Native Terminal CLI & Pure HTTP/SSE JSON API**: Streaming inline REPL, headless `-p` execution, deterministic 0-LLM subcommands (`case`, `branch`, `review`, `merge`, `history`, `plugins`), and pure API daemon (`serve --port 0`).
