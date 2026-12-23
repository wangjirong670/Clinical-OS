# Changelog

All notable changes to **Clinical-OS** are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.2.0] - 2026-12-23

> **Restrained `LuoYin v0.1.2` Kernel Rebaseline, `ClinicalToolPolicy`, and Full E2E Verification**: Rebaselines Clinical-OS cleanly onto the restrained, domain-neutral [**`LuoYin v0.1.2`**](https://github.com/wangjirong670/LuoYin/releases/tag/v0.1.2) kernel, enforces read-only MCP admission at the distribution layer via `ClinicalToolPolicy`, hardens evaluator tolerance/domain bounds, and brings full end-to-end test coverage to both `clinical_formulas` and `ClinicalToolPolicy`.

### Added
- **End-to-End Verification Coverage (`tests/clinical_distro_e2e.rs`)**:
  - `slot1_clinical_formulas_enforces_domain_bounds_and_seals_verified_checks`: verifies deterministic `FAIL` hard-blocking, `UNVERIFIED` fail-closed handling on pediatric eGFR (`age_years < 18`), and `PASS` dual-parent sealing with `refs/notes/verify` read-back.
  - `clinical_tool_policy_filters_registry_and_engine_mcp_tools`: verifies both `ToolRegistry::apply_policy` and full `build_clinical_engine` assembly against a local Streamable HTTP mock MCP endpoint (`readOnlyHint: true` exposed, `readOnlyHint: false` hidden).

### Changed
- **Rebaselined onto the restrained `LuoYin v0.1.2` kernel line**: removed CLI dependence on retired control-plane APIs; kernel remains domain-neutral and provides one restrict-only `ToolPolicy` admission slot.
- **Clinical tool admission policy (`src/distro/policy.rs`)**: `ClinicalToolPolicy` exposes only MCP tools explicitly declared `readOnlyHint=true` to the main model while keeping policy strictly outside the kernel.
- **Dynamic CLI version strings (`src/config.rs`, `src/cli/commands.rs`)**: removed hardcoded `v1.0` strings in CLI help and REPL banners in favor of `CARGO_PKG_VERSION`.
- **Governance Charter (`AGENTS.md`, `AGENTS.zh-CN.md`)**: codified the five systems engineering iron laws (mechanism vs policy, userspace-first, one-way dependency & monotonic restriction, push-down-first, immutable public releases).

### Fixed
- **Deterministic clinical evaluators (`src/distro/evaluators.rs`, `src/distro/formulas.rs`)**: claim-supplied tolerances may only tighten evaluator policy caps; daily dose checks require `doses_per_day`; eGFR is restricted to adults (`>= 18`); floating-point rounding no longer causes false `FAIL` on valid zero-tolerance arithmetic.

### Verification Baseline
- `cargo fmt --check` (0 diffs)
- `cargo clippy --locked --all-targets -- -D warnings` (0 warnings)
- `cargo test --locked` (**40 passing distro & E2E tests**: 33 unit + 7 integration E2E)

## [1.1.0] - 2026-12-22

> **Cross-Specialty Deterministic Formulas (`clinical_formulas`), Ready-to-Use Demo Plugin, and `LuoYin v0.1.3` Kernel Upgrade**: Adds a second cross-specialty pure-math evaluator on Kernel Slot 1, ships a zero-copyright clinical plugin fixture for instant onboarding, and upgrades the embedded upstream kernel to [**`LuoYin v0.1.3`**](https://github.com/wangjirong670/LuoYin/releases/tag/v0.1.3).

### Added
- **Kernel Slot 1 · `clinical_formulas` (`src/distro/formulas.rs`, `src/distro/mod.rs`, `src/distro/profile.rs`)**:
  - Cross-specialty pure-math deterministic `CheckEvaluator` supporting four universal clinical formulas with live `LiveSourceSha256` TOCTOU anchoring and zero fail-open behavior:
    - `bmi` (Body Mass Index, `kg/m²`)
    - `bsa_mosteller` (Body Surface Area via Mosteller formula, `m²`)
    - `crcl_cockcroft_gault` (Creatinine Clearance via Cockcroft-Gault, `mL/min`, supporting `mg/dL` and `umol/L` with `88.4` conversion)
    - `egfr_ckd_epi_2021` (race-free CKD-EPI 2021 eGFR, `mL/min/1.73m²`, supporting `mg/dL` and `umol/L`)
  - Missing parameters, out-of-range inputs, or unknown units honestly return `UNVERIFIED`; mismatched calculations hard-block with `FAIL`.
- **Zero-Copyright Example Clinical Plugin (`examples/demo-clinical-plugin/`)**:
  - Added a complete, ready-to-import `.claude-plugin` sample (`plugin.json`, `skills/weight-dose-audit/SKILL.md`, `sources/pediatric_dosing_demo.md`, and `README.md`) plus an automated plugin loading E2E test (`tests/clinical_distro_e2e.rs`).

### Changed
- **Upstream Kernel Upgrade (`Cargo.toml`, `Cargo.lock`)**: Upgraded `luoyin-ledger`, `luoyin-runtime`, and `luoyin-daemon` from `LuoYin v0.1.2` to [**`LuoYin v0.1.3`**](https://github.com/wangjirong670/LuoYin/releases/tag/v0.1.3), inheriting:
  - **Session-wide token & Prompt Cache telemetry**: `SessionUsageSummary` aggregated across OpenAI inclusive & Anthropic additive accounting conventions on `GET /api/sessions/{id}` and `POST /api/sessions/{id}/restore`.
  - **Dedicated lightweight compaction model routing**: Persisted `compact_profile_id`, human-HTTP `PUT /api/provider/compact-profile`, and lock-free async `compact_session_async` with deterministic fallback.

### Verification Baseline
- `cargo clippy --locked --all-targets -- -D warnings` (0 warnings)
- `cargo test --locked` (**35 passing distro & E2E tests**; underlying kernel verified by `LuoYin v0.1.3` workspace suite)

## [1.0.1] - 2026-12-21

> **Kernel Maintenance Sync (`LuoYin v0.1.2`)**: Upgrades the embedded upstream kernel from `LuoYin v0.1.1` to [**`LuoYin v0.1.2`**](https://github.com/wangjirong670/LuoYin/releases/tag/v0.1.2) (`64bbdab`), bringing ledger lifecycle management, enhanced provider profile persistence, and full human-HTTP MCP/plugin management to Clinical-OS without altering clinical invariants or kernel extension slots.

### Changed
- **Upstream Kernel Upgrade (`Cargo.toml`, `Cargo.lock`)**: Pinned `luoyin-ledger`, `luoyin-runtime`, and `luoyin-daemon` to `LuoYin` `tag = "v0.1.2"` (`64bbdab`), inheriting:
  - **Ledger lifecycle APIs**: out-of-repo `display_name` aliasing, read-only archive state with `409 ledger_archived` write guards, and unsealed-only ledger deletion (`403 ledger_has_sealed_history` on sealed ledgers) with orphan session cleanup (`PATCH`/`DELETE /api/ledgers/{ledger_id}`).
  - **Provider configuration & profiles**: `api_key_env` resolution (`override > env > none`) with explicit `null`/empty clearing and zero plaintext echo, `context_window_tokens` & `auto_compact_percent` persistence wired to automatic compaction thresholds, and explicit `clear_reasoning_effort` clearing.
  - **MCP & Plugins human-HTTP management**: full redacted `mcp_servers` status reporting, per-server MCP CRUD & JSON import (`GET/PUT/DELETE /api/mcp/servers*`, `POST /api/mcp/servers/import-json`) with incremental `env`/`headers` merge and `403 plugin_mcp_managed` protection; local plugin directory import, persisted enable/disable toggling coupled to skills/sources/plugin MCPs, uninstall, and hot reload (`GET/POST/PATCH/DELETE /api/plugins*`). All write endpoints remain strictly human-HTTP-only and excluded from LLM `ToolRegistry`.
- **Reference CLI Adaptation (`src/cli/mod.rs`, `src/cli/commands.rs`)**: Mapped `DaemonError::Forbidden` to `EXIT_POLICY_DENIED` and aligned `/model set` `UpdateProviderConfigInput` fields with `LuoYin v0.1.2`.

### Verification Baseline
- `cargo clippy --locked --all-targets -- -D warnings` (0 warnings)
- `cargo test --locked` (**30 passing distro & E2E tests**; underlying kernel verified by `LuoYin v0.1.2` workspace suite)

## [1.0.0] - 2026-12-21

> **Reference Clinical Distribution #0 on `LuoYin v0.1.1` (Mechanism vs. Policy Separation)**: `v1.0.0` marks the architectural graduation of Clinical-OS from a self-contained monolith (permanently preserved at tag `v0.7.0`) into the reference clinical distribution built on the pure-Rust universal fact-ledger and thin cognitive kernel [**`LuoYin` (落印) `v0.1.1`**](https://github.com/wangjirong670/LuoYin). Distribution Rust code drops **89.1%** (`55,753` → `6,090` LOC; `83` → `18` files) while retaining full clinical invariants, dual clinical kernel slots, read-only diagnostics, and the low-friction Reference CLI.

### Added
- **Clinical Distro Assembly Layer (`src/distro/{mod,profile,server,doctor}.rs`)**:
  - Wires `CLINICIAN.md` human-only preference snapshotting, `enable_plugin_author = true`, and objective `clinical_dose_unit` parameter-contract metadata into `luoyin_daemon::DaemonEngine::with_extensions(...)`.
  - Layers five-group strictly read-only `GET` / `OPTIONS /api/doctor` diagnostics (with loopback/Tauri CORS, creating zero directories and leaking zero secrets) cleanly over `luoyin_daemon::build_router()`.
- **Kernel Slot 1 · `clinical_dose_unit` (`src/distro/evaluators.rs`)**:
  - Cross-specialty pure-math deterministic `CheckEvaluator` supporting `mode: "unit_convert"` (exact mass `ng/mcg/mg/g/kg` & volume `uL/mL/L`, rejecting cross-dimension conversions with `FAIL`) and `mode: "weight_dose"` (`weight_kg × dose_per_kg × doses_per_day` single/daily checks).
  - Computes live `source_sha256` via `LiveSourceSha256` when `source_rel_path` is provided so TOCTOU re-checks anchor cleanly at `MainGate`; missing fields or unknown units always return `UNVERIFIED` (never fail-open).
- **Kernel Slot 2 · `ClinicalGatePolicy` (`src/distro/policy.rs`)**:
  - LSM-style restrict-only `GatePolicy` enforcing valid `X-Clinical-Encounter` values (`outpatient`, `follow-up`, `inpatient`, `emergency`, `consultation`) and requiring non-empty objective rationale in commit `body` for every red-ink reversal (`Posting-Kind: correction`).
- **Live End-to-End Evaluation & Verbatim Trace Archive (`docs/v1.0-live-eval.md`, `docs/v1.0-live-eval.zh-CN.md`, `docs/eval/v1.0/*.json`)**:
  - Published complete side-by-side live runs comparing `v0.7.0` cloud (`deepseek-flash`), `v1.0.0` cloud (`deepseek-flash`), and `v1.0.0` 100% local offline (`qwen4-35b-a3b-compact` on Strata) with verbatim prompts, reasoning traces, tool sequences, `rx_plan.md` drafts, replies, native `git notes --ref=verify`, `ClinicalGatePolicy` rejections, and `git log --first-parent` chains.

### Changed
- **Breaking — Full Alignment to Frozen `LuoYin` On-Disk ABI & HTTP/SSE Syscalls**:
  - Migrated routes from `/api/cases/*` (`case_id`) to `/api/ledgers/*` (`ledger_id`), `/api/clinician` to `/api/operator` (still backed by `CLINICIAN.md`), `Posting-Kind: visit` to `Posting-Kind: entry` + optional `extra_trailers: [["X-Clinical-Encounter", "..."]]`, and Git Notes ref from `refs/notes/clinical-verify` to `refs/notes/verify` anchored on `<merge_commit>^2`. See the migration table in [`README.md`](README.md).
- **Rust Edition & Toolchain**: Upgraded to Rust `edition = "2024"`, `rust-version = "1.95"`, pinned directly to `LuoYin` `tag = "v0.1.1"` (`d8097d7`, including trailing TCP `RST` tolerance for local HTTP/1.0 inference servers).
- **Reference CLI Migration (`src/cli/*`)**: Migrated interactive REPL (`@` four-namespace completion, `Ctrl+V`/`Alt+V` clipboard PNG capture, `/attach`, `/copy`, `/export`, `/case`, `/branch`, `/review`, `/merge` with strict EOF cancel & explicit final confirmation, `/timeline`, `/model`, `/source`, `/clinician`, `/doctor`, `/mcp`, `/<skill>`), headless `-p`, and 0-LLM subcommands directly onto `luoyin_daemon::DaemonEngine`.
- **CI Hardening (`.github/workflows/ci.yml`)**: Added `cargo clippy --locked --all-targets -- -D warnings` alongside `cargo test --locked` across Linux, Windows, and macOS.

### Verification Baseline
- `cargo clippy --locked --all-targets -- -D warnings` (0 warnings)
- `cargo test --locked` (**30 passing distro & E2E tests** in this repository; underlying kernel invariants verified by `LuoYin v0.1.1` test suites)
- Live cloud (`deepseek-flash`): `58 ms` boot, `38,163` input tokens (`-37.7%` vs `v0.7.0`), `92.6%` Prompt Cache hit rate, `13/13` zero-error tools, 🟢 `PASS 6/6`, `4/4` Slot 2 policy checks, native `git notes` verified.
- Live local offline (`qwen4-35b-a3b-compact`): `61 ms` boot, 5/5 turns zero stream drops (`27.7–31.3 tok/s`), `10/10` zero-error tools, 🟡 `UNVERIFIED (5/1/0)` catching omitted `dose_unit` without fail-open, `4/4` Slot 2 policy checks, native `git notes` verified.

## [0.7.0] - 2026-12-19

> **Open Frontend HTTP/SSE Parity & Multi-Provider Profiles**: Core clinical invariants and the frozen kernel boundary introduced in `v0.6.0` remain unchanged. `v0.7.0` completes the decoupled HTTP/SSE JSON API surface required by standalone desktop/web workbenches and adds multi-provider profile management, optional `reasoning_effort` passthrough, and deterministic tool enhancements.

### Added
- **Open HTTP/SSE API Parity & Local CORS (`src/server.rs`, `src/api/{cases,config,sessions}.rs`, `tests/v061_http_api_parity.rs`)**:
  - Exposed deterministic clinical timeline (`GET /api/cases/{id}/timeline`), deterministic Markdown export (`GET /api/cases/{id}/export`), working-branch deletion (`DELETE /api/cases/{id}/branches/{branch}`), read-only source mount management (`GET/POST/DELETE /api/sources`), five-group read-only diagnostics (`GET /api/doctor`), human-authored `CLINICIAN.md` inspection/update (`GET/PUT /api/clinician`), MCP reload (`POST /api/mcp/reload`), and session deletion (`DELETE /api/sessions/{session_id}`).
  - Enabled loopback/local CORS with explicit `x-clinical-session-id` response header exposure for decoupled browser and desktop clients.
- **Multi-Provider Profiles & Optional `reasoning_effort` (`src/config.rs`, `src/engine.rs`, `src/api/config.rs`, `src/provider/*.rs`)**:
  - Added persistent named `provider_profiles` CRUD and active-profile switching (`GET/PUT/DELETE /api/provider/profiles`, `POST /api/provider/profiles/{id}/activate`) without exposing plaintext keys.
  - Added optional `profile_id` support to `POST /api/provider/probe` so editing an inactive saved profile can probe available models using its saved private key without re-entering plaintext secrets, while never borrowing the active profile's key or leaking keys across providers.
  - Added optional `reasoning_effort` passthrough across `openai-chat`, `openai-responses`, `anthropic-messages`, and `mock`.
- **Deterministic Tool Enhancements (`src/tools/calc.rs`, `src/tools/case_tools.rs`)**:
  - Added standard deterministic math functions (`sqrt`, `ln`, `log10`, `exp`, `floor`, `ceil`) to `calc`.
  - Exposed deterministic `main` clinical timeline readback in `case_read` and clarified out-of-range line hints.
- **macOS CI & Prebuilt Archive Support (`.github/workflows/{ci,release}.yml`)**:
  - Added `macos-latest` (`darwin-aarch64`, experimental/unsigned) to CI tests and release archive packaging alongside `linux-x86_64` and `windows-x86_64`.

### Changed
- **Verification Coverage**: Expanded offline automated test coverage to **346 passing tests** across **21 suites** (`cargo test --locked`, zero external network required) and `~40k` Rust LOC across **65 files** in `src/`.

## [0.6.0] - 2026-12-18

> **Core-Frozen Milestone**: With `v0.6.0`, the pure-Rust UI-agnostic Clinical-OS core runtime is feature-complete and enters a frozen, read-only-by-default maintenance posture (changes limited to real observed bugs, invariant fixes, or explicitly scoped future work).

### Added
- **Deterministic Read-Only Clinical Timeline (`src/ledger/timeline.rs`, `tests/phase4_timeline.rs`)**:
  - Zero-LLM `clinical-os timeline --case <CASE_ID> [--json]` subcommand and REPL `/timeline` projecting all `main` first-parent postings sorted by `Occurred-At` (timezone-normalized) with `main` parent-chain tie-breaking.
  - Explicitly separates **currently effective** clinical facts from **reversed / superseded** entries (`Corrects-Commit` / `corrected_by`) while rejecting malformed `Occurred-At` trailers deterministically (`InvalidTrailer`, never silently skipping).
- **Low-Friction Reference CLI Primitives (`src/cli/{attach,clipboard,at,doctor,commands,repl}.rs`)**:
  - **Clinical Output Exits**: `/copy` (copies the last non-empty `Done` assistant reply to the OS clipboard with injectable test boundary) and `/export [path]` (0-LLM deterministic Markdown export of current case `main`, defaulting to `<data_dir>/exports/<case_id_prefix>-main.md`).
  - **Zero-Friction Attachments & Clipboard Images**: `/attach [<file>|clear]` reusing out-of-repo `AttachmentStore` (50 MiB cap, sha256 dedup, directory rejection, never copied into case repos) plus `Ctrl+V` / `Alt+V` clipboard PNG capture (`arboard` + `image`, immediate `Cmd::Repaint` hint redraw, `Enter` to stage, `Ctrl+C`/EOF to discard without writing to disk; plain text falls through to default paste).
  - **`@` Path Completion & Reference Staging**: Tab completion across local files (`@<path>` / `@"<path>"`), primary source (`@primary:`), named sources (`@source:<alias>/`), plugin sources (`@plugin:<name>/`), and active case branch/main (`@case:`), including quoted namespace continuation; existing local files auto-stage on submit while missing/unreadable path-like references show gentle non-blocking notices (plain mentions like `@Alice` stay silent).
  - **Clinician Preferences & Explicit Skill Invocation**: `/clinician [edit]` (inspect `CLINICIAN.md` path/snapshot/content or edit via `$EDITOR` with automatic untouched-placeholder cleanup across normal exit, non-zero exit, and launch failure; mid-session snapshots never hot-reload) and `/<skill-name>` explicit Tab-completed invocation (built-in slash commands take precedence, supports `@` references).
  - **One-Command Read-Only Diagnostics (`/doctor`)**: Async five-group health check covering provider `/models` reachability, read-only source mounts, plugin manifest/frontmatter load diagnostics (including `SKILL.md` paths), `CLINICIAN.md` snapshot/preview status, and case ledger stale locks / `main_monotonicity` — strictly read-only without creating `<data_dir>/cases` or mutating state.

### Changed
- **Boundary Hardening & Switch Hygiene**:
  - Cached `last_reply` and `pending_attachments` clear only after successful session/case switches (`/clear`, `/reset`, `/case new|use|clear`, `/resume <id>` with session pre-check), while failed/read-only commands and same-case branch switches preserve staged state.
  - `read_source` and `case_read(read_file)` append pure parameter-contract reminders on prefixed-path failures without mutating arguments or adding System Prompt rules; truncated deleted-file hints in `branch_diff` point cleanly to `target="main"`.
  - Extracted shared pure-text matching and line-window helpers into private `src/text_search.rs` (`mod text_search;`, zero new public API) while keeping `search_source` and `case_read(search)` boundaries, error types, and output wording verbatim unchanged.
- **Dependencies**: Added minimal feature-trimmed `arboard = { version = "3", default-features = false, features = ["image-data"] }` (pure-Rust `x11rb` on Linux, zero C header deps) and `image = { version = "0.25", default-features = false, features = ["png"] }`.
- **Verification Coverage**: Expanded offline automated test coverage to **313 passing tests** across **20 suites** (`cargo test --locked`, zero external network required) and `~36k` Rust LOC across **65 files** in `src/`, plus live Windows Terminal and real-model (`deepseek-flash`) smoke verification.

## [0.5.0] - 2026-12-17

### Added
- **Read-Only Subagent Isolation (`src/tools/subagent.rs`, `tests/v04a_subagent.rs`)**:
  - Single synchronous `subagent` primitive executing in an isolated empty history with dual enforcement (`ToolRegistry::read_only_for_context` + `ToolExecutor::new_read_only`), physically excluding branch writes, `plugin_author`, recursive `subagent`, and `MainGate`.
  - Backward-compatible `model_profiles` in `config.json` (with `[REDACTED]` debug masking and `.env` key fallback) for heterogeneous cross-model red-teaming and heavy reference synthesis without mutating the main session's Prompt Cache static prefix.
  - Per-tool timeout hook (`Tool::timeout`, 300s default for subagents), child cancellation token propagation, and bounded 24 KiB UTF-8 output truncation with explicit `truncated` / byte metadata.
- **Thin Pure-Rust Standard MCP Client (`src/mcp/*`, `tests/v04b_mcp.rs`)**:
  - Zero heavyweight MCP framework dependencies (zero new external crates added to `Cargo.lock`).
  - Stable discovery of global (`<data_dir>/.mcp.json`) and plugin (`<plugin_root>/.mcp.json`) servers with `${ENV_VAR}` and `${CLAUDE_PLUGIN_ROOT}` expansion, per-server error isolation, and secret redaction.
  - Cross-platform zero-orphan child process containment: Windows Job Object (`KILL_ON_JOB_CLOSE`, suspended-create assignment) and Unix process group (`setpgid` + Linux `PR_SET_PDEATHSIG`), plus bounded 8 MiB Stdio framing and transparent crash reconnection.
  - Streamable HTTP transport reusing `reqwest` + `eventsource-stream` with `Mcp-Session-Id` lifecycle, JSON/SSE handling, and bounded handshake backoff on `429/502/503/504`.
  - Out-of-repo spill (`<data_dir>/mcp_outputs/<sha256>.*`) for oversized text (>16 KiB) and decoded images, re-readable via existing `read_attachment` / `view_image`; MCP outputs are strictly observation-only and never grant 🟢 `PASS`.
  - Session-snapshotted MCP tool lists (preserving Prompt Cache static prefixes), read-only MCP tool filtering for subagents (`annotations.readOnlyHint == true` or `"read_only": true`), `plugin_author` hard block on `.mcp.json` writes, `/mcp [reload]` REPL command, `clinical-os mcp [--json]` 0-LLM subcommand, and `mcp_servers` summary in `GET /api/workspace/status`.

### Changed
- Expanded automated test coverage to **224 passing tests** across 19 suites (`cargo test --locked`, offline, zero external network required) and `~32k` Rust LOC across 59 files in `src/`.

## [0.4.2] - 2026-12-17

### Added
- Full English editions of [`AGENTS.md`](AGENTS.md) and [`INVARIANTS.md`](INVARIANTS.md) paired with symmetric Chinese editions ([`AGENTS.zh-CN.md`](AGENTS.zh-CN.md) and [`INVARIANTS.zh-CN.md`](INVARIANTS.zh-CN.md)).
- Verbatim `HTTP 422 Unprocessable Entity` red-light hard-block JSON response captured from the `v0.4.2` binary in both `README.md` and `README.zh-CN.md`.
- Lightweight repository maintenance templates (`.github/dependabot.yml`, `.github/PULL_REQUEST_TEMPLATE.md`, `.github/ISSUE_TEMPLATE/`).

### Changed
- Adopted explicit **UI-agnostic core** positioning across `Cargo.toml`, `CITATION.cff`, `README.md`, `README.zh-CN.md`, `AGENTS.md`, and `INVARIANTS.md` (removed `command-line-utilities` category from `Cargo.toml`; positioned the bundled CLI as a lightweight Reference CLI decoupled from undecided future frontend forms).
- Replaced the terminal-styled demo graphic with a UI-agnostic conceptual flow schematic (`docs/assets/red-light-gate-diagram.png`) and updated the repository Social Preview banner.
- Reframed the 6-case longitudinal table as an **Internal Exploratory Evaluation** with explicit methodology, date, model, and reproducibility boundaries; added explicit `v0.4.2` counting baselines for LOC and automated tests.
- Aligned planned roadmap milestones to strict SemVer (`v0.5.0` / `v0.6.0`), added maintainer-interpretation / not-legal-advice wording to the AGPL-3.0 scope summary, and clarified commercial licensing contact via the individual copyright holder (`wangjirong670`).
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
