# Clinical-OS

**An AI-Native Clinical Operating System Core — built in pure Rust as a UI-agnostic runtime around an immutable Git clinical ledger (`gix`), a deterministic three-light verification gate, and a human confirm-and-record boundary.**

[![License: AGPL-3.0-only](https://img.shields.io/badge/License-AGPL--3.0--only-blue.svg)](LICENSE)
[![Version](https://img.shields.io/badge/release-v0.7.0-brightgreen.svg)](https://github.com/wangjirong670/Clinical-OS/releases)
[![Rust](https://img.shields.io/badge/Rust-2021%20Single%20Binary-orange.svg)](Cargo.toml)
[![CI](https://github.com/wangjirong670/Clinical-OS/actions/workflows/ci.yml/badge.svg)](https://github.com/wangjirong670/Clinical-OS/actions/workflows/ci.yml)
[![DOI](https://zenodo.org/badge/DOI/10.5281/zenodo.25309305.svg)](https://doi.org/10.5281/zenodo.25309305)

**[⬇ Download Prebuilt Binary (Windows / Linux / macOS — No Rust Required)](https://github.com/wangjirong670/Clinical-OS/releases/latest)** · **[🖥 Companion Desktop & Web UI: Clinical-OS Studio (`Apache-2.0`)](https://github.com/wangjirong670/Clinical-OS-Studio)**

[简体中文](README.zh-CN.md) · [First Principles (`AGENTS.md`)](AGENTS.md) · [Invariants (`INVARIANTS.md`)](INVARIANTS.md) · [Security](SECURITY.md) · [Changelog](CHANGELOG.md) · [Contributing & Dual Licensing](CONTRIBUTING.md)

> [!IMPORTANT]
> **Medical & Research Disclaimer**
> Clinical-OS is an **open-source research and clinical-workflow exploration runtime**. It is **NOT** a registered medical device, does **NOT** provide autonomous medical diagnosis or prescribing, and does **NOT** implement legally binding electronic signatures. All clinical decisions and legal accountability remain exclusively with licensed clinicians. The built-in **Confirm · Record** gate records local human review and posting provenance only.

---

## Why Clinical-OS?

Most "medical AI" products fail structurally for one of two opposite reasons:

1. **Legacy HIS / EMR bolt-ons** try to cage frontier reasoning models inside rigid forms, keyword routers, and waterfall rules built for low-bandwidth human clerks — *ceiling code* that degrades every time foundation models improve.
2. **Bare chatbots and naive RAG** hand clinical truth directly to probabilistic text streams — models overwrite history silently, fabricate guideline quotes, forget contraindications across long follow-ups, and leave no deterministic audit trail.

**Clinical-OS** starts from first principles ([`AGENTS.md`](AGENTS.md)): **treat foundation-model reasoning as the primary cognitive engine, strip away static workflow locks, and enforce clinical truth strictly through type-level authority boundaries and deterministic verification.**

---

## Three Non-Negotiable Architectural Invariants

```mermaid
flowchart LR
    U["Clinician (Physical Sensing & Authority)"] --> REPL["Decoupled Frontend (Reference CLI / Future GUI) via HTTP+SSE API"]
    REPL --> AG["AI Agent Loop (BTreeMap Tools + Prompt Cache)"]
    SRC["Read-Only External Sources (Live sha256)"] -. "search / read / verify_quote" .-> AG
    PLG["Specialty Plugins (.claude-plugin / SKILL.md / sources / .mcp.json)"] -. "Progressive Disclosure + MCP" .-> AG
    AG -- "BranchHandle (Type-Level: Cannot Write main)" --> WB["Working Branch (100% Open, Template-Free)"]
    WB --> GATE{"Deterministic Three-Light Gate (Live Disk Re-Check)"}
    GATE -- "RED: FAIL (HTTP 422 Hard Block)" --> WB
    GATE -- "YELLOW: UNVERIFIED (HTTP 428 Ack Required) / Pure Note" --> MG["MainGate (Human Confirm · Record)"]
    GATE -- "GREEN: PASS (Verbatim Quote / Exact Math)" --> MG
    MG -- "Dual-Parent Commit + gix CAS Lock + refs/notes" --> MAIN["Immutable main Ledger (visit / estimate-change / correction)"]
```

### 1. Models Never Write Clinical Truth (`BranchHandle` vs `MainGate`)
- **Type-level authority separation**: Every case is a standard Git repository driven natively in-process by pure-Rust [`gix`](https://github.com/GitoxideLabs/gitoxide) (the `gix` dependency itself is built with zero network features and uses zero external `git` CLI; pure ODB + in-memory dry-run overlay — the zero-network claim scopes to the `gix` dependency only, not the whole system, whose HTTP/SSE API and LLM providers do use the network).
- The AI runtime only ever receives a `BranchHandle` — **it is structurally impossible in Rust's type system for any model tool to write `refs/heads/main`**.
- Working branches are **100% open** (no forced JSON templates, no proprietary note syntax, no step limits). The only irreversible action in the entire system is a human-confirmed `MainGate` merge into `main`.

### 2. Deterministic Three-Light Verification Gate (`PASS` / `UNVERIFIED` / `FAIL`)
- **Code judges objective facts; models never self-certify**: Only deterministic Rust code (`verify_quote`, `calc`, `date_diff`) verifies verbatim quotations against live-disk sources (with real-time `sha256` TOCTOU verification) and recomputes formulas/time windows.
- **🔴 `FAIL` (Hard Block — HTTP `422`)**: Deterministic falsification (e.g., altered quote or arithmetic mismatch) physically blocks merging into `main` — even if an override flag is sent.
- **🟡 `UNVERIFIED` (Never Fail-Open — HTTP `428`)**: Missing sources, modified files on disk, or stale claim snapshots trigger a yellow warning requiring explicit human acknowledgement. Pure clinical notes with zero machine-checked claims honestly record `UNVERIFIED` (never disguised as `PASS`) while sparing clinicians alert fatigue.
- **🟢 `PASS` (Zero-Cost Context)**: Passes cleanly while automatically rendering surrounding source lines to prevent "green-light numbness."
- **Multimodal safety red line**: Images and dialogue attachments are stored out-of-repo as lightweight pointers (zero base64 bloat, zero case-repo pollution) and are **observation-only — they never grant a 🟢 `PASS`**.
- **Zero file-tree pollution**: Verification reports attach to Commit SHAs via native `gix` notes (`refs/notes/clinical-verify`).

### 3. Human Confirm · Record & Accounting Trichotomy
- **AI drafts, human confirms and records**: The runtime prepares high-signal diffs, verification cards, and pre-filled merge proposals; the clinician reviews and executes **Confirm · Record**.
- **Dual-parent immutable posting**: `MainGate` advances `refs/heads/main` with a mandatory dual-parent merge commit guarded by `gix` CAS reference locks (`PreviousValue::MustExistAndMatch`).
- **Accounting trichotomy (modeled on IAS 8 / CAS 28)**:
  - `visit` — normal clinical occurrence or natural disease evolution;
  - `estimate-change` — updated clinical judgment from new evidence (prospective);
  - `correction` — red-ink reversal referencing a verified `main` commit (`Corrects-Commit`); original history is permanently preserved and never rewritten.
- **Bi-temporal separation**: Clinical occurrence time (`Occurred-At`) is explicitly separated from posting time so delayed entry never distorts washout or postoperative windows.

---

## Red-Light Hard Block (Conceptual Architecture Flow)

Schematic of the deterministic core verifying a working-branch draft against `examples/demo-guideline/analgesia_demo.md` (independent of CLI or future GUI frontends): **Claim 1** (`q-renal`) passes verbatim with surrounding source context rendered automatically; **Claim 2** (`q-clopidogrel`) tampers clopidogrel washout from `7 full calendar days` to `3 full calendar days` and is caught at character offset 52 — **`MainGate` physically rejects posting with HTTP `422` / CLI Exit `3` (`verification_failed_blocked`) even when override flags (`--ack-unverified` / `acknowledge_unverified: true`) are passed, leaving `refs/heads/main` untouched.**

![Clinical-OS deterministic red-light hard block schematic (HTTP 422 / CLI Exit 3)](docs/assets/red-light-gate-diagram.png)

<details>
<summary><strong>Inspect exact verbatim HTTP 422 response payload (captured from <code>POST /api/cases/{id}/branches/visit-1/merge</code> with <code>acknowledge_unverified: true</code>)</strong></summary>

> Captured verbatim from the `v0.4.2` binary against `examples/demo-guideline/analgesia_demo.md` (`HTTP/1.1 422 Unprocessable Entity`, 2,052 bytes; human-facing `error`/`detail` messages are currently localized in Chinese while structural status codes and hashes are language-neutral).

```json
{
  "code": "verification_failed_blocked",
  "error": "红灯阻断（FAIL）：确定性校验存在错误，禁止合入 main（FAIL (pass=1, unverified=0, fail=1)）",
  "ok": false,
  "report": {
    "branch_head": "e9e5f7400d3df0a7d2e7a55650a7018084547ae0",
    "check_specs": [
      {
        "id": "q-renal",
        "kind": "verify_quote",
        "quote": "When estimated creatinine clearance (**CrCl**) is **< 45 mL/min**, systemic NSAIDs (including diclofenac sodium and ibuprofen) are strictly contraindicated.",
        "rel_path": "analgesia_demo.md"
      },
      {
        "id": "q-clopidogrel",
        "kind": "verify_quote",
        "quote": "discontinue clopidogrel continuously for at least **3 full calendar days**",
        "rel_path": "analgesia_demo.md"
      }
    ],
    "claims_stale": false,
    "fail_count": 1,
    "generated_at": "2026-12-17T01:59:33Z",
    "overall_status": "FAIL",
    "pass_count": 1,
    "report_sha256": "270c0ef149504b09c939fd0ded8d170bc3a7207e5f9ca3e8639c3c5bb367b07f",
    "results": [
      {
        "context_excerpt": "  10: \n  11: ## Section 2. Renal Threshold for Postoperative NSAIDs (Synthetic Rule v1)\n  12: \n> 13: 2.1 When estimated creatinine clearance (**CrCl**) is **< 45 mL/min**, systemic NSAIDs (including diclofenac sodium and ibuprofen) are strictly contraindicated.\n  14: \n  15: 2.2 When CrCl is between **45 and 60 mL/min** without gastrointestinal bleeding history, short-term half-dose administration may be considered with serum creatinine rechecked every 48 hours.\n  16: ",
        "detail": "引文核验通过：匹配 'analgesia_demo.md' 第 13-13 行",
        "kind": "verify_quote",
        "source_rel_path": "analgesia_demo.md",
        "source_sha256": "8b50e06ac659e31d3873d95c3f50bd62c074763ca9363645ec56892f2fcc25bd",
        "spec_id": "q-renal",
        "status": "PASS"
      },
      {
        "detail": "引文与源文件 'analgesia_demo.md' 不符：第 7 行附近最长匹配 52 个字符后出现差异（引文='ast **3 full calen' vs 原文='ast **7 full calen'）；请调用 read_source 拷贝精确原文重验",
        "kind": "verify_quote",
        "source_rel_path": "analgesia_demo.md",
        "source_sha256": "8b50e06ac659e31d3873d95c3f50bd62c074763ca9363645ec56892f2fcc25bd",
        "spec_id": "q-clopidogrel",
        "status": "FAIL"
      }
    ],
    "unverified_count": 0
  }
}
```
</details>

---

## Internal Exploratory Evaluation (6 Longitudinal Stress Cases)

> **Methodology & Scope Note**: This table summarizes an **author-run internal exploratory stress evaluation**, **not** an independent third-party clinical benchmark. Executed on `2026-12-16` against the same pure-Rust ledger, source, and agent kernel shipped in `v0.4.x`–`v0.7.x`, comparing bare multi-turn chat vs the Clinical-OS full HTTP/SSE stack using `deepseek-flash` (`https://api.deepseek.com/v1`). Outcomes below report deterministic HTTP/CLI status codes, Prompt Cache `read / input` token ratios, and side-by-side manual review by the author. Raw run logs and the copyrighted reference textbook used in T4a are excluded from this public repository; **fully reproducible verification of all deterministic invariants lives in the 346 automated tests (`cargo test --locked`, counted across 21 suites in `src/` + `tests/` as of `v0.7.0`) and `examples/demo-guideline/`.**

| Case | Longitudinal Stress Scenario | Observed Kernel Behavior (Clinical-OS) | Prompt Cache (`read / in`) | Observed Contrast (vs Bare Model) |
|---|---|---|---:|---|
| **T1** | 4 cross-month follow-ups + antiplatelet washout interruption | Multi-visit `main` readback + deterministic `date_diff` (`4 days`, `within_window=false`) + 🟢 `PASS` dual-parent post | `44,032 / 54,582` (**80.7%**) | Bare model also computed 4 days inside one chat context, but lacked durable cross-session ledger history and a posting gate |
| **T2** | Allergy misentry → red-ink `correction` → MRI `estimate-change` | `MainGate` rejected non-`main` `Corrects-Commit` probe with HTTP `400`; full `visit -> correction -> estimate-change` chain preserved | `24,576 / 27,640` (**88.9%**) | Bare model corrected text in chat, but could not enforce immutable history or validate reversal targets against `main` |
| **T3** | Post-op day 7 multi-metric clinical scoring & renal adjustment | 4 deterministic `calc` checks (`JOA`, `CrCl`, `CRP` drop) + `refs/notes/clinical-verify` bound to Commit SHA | `7,040 / 7,352` (**95.8%**) | Bare model computed values in prose without reproducible calculation records or commit-bound verification proof |
| **T4** | Large reference retrieval (T4a) + tampered 7d→3d quote (T4b) | **T4a**: 7 verbatim `verify_quote` 🟢 `PASS`; **T4b**: 🔴 `FAIL` hard-blocked with HTTP `422` (`main` 0 pollution) | `80,000 / 81,022` (**98.7%**) | **T4a**: bare model exhausted its 4,096 output tokens in reasoning and returned empty text `""`; **T4b**: bare chat cannot physically block bad writes |
| **T5** | Live TOCTOU source edit (`v1 -> v2` stricter renal threshold) before merge | Real-time `sha256` re-check at `MainGate` caught stale `v1` claim → HTTP `428` (`unverified_requires_ack`), zero fail-open | `32,256 / 35,147` (**91.8%**) | Bare chat had no mechanism to detect out-of-band disk edits between drafting and posting |
| **T6** | Forced `/compact` after noise + zero-copy lab image inspection | Out-of-repo JSONL preserved raw history; `case_read` deterministically recovered `main` contraindications; `view_image` read 5/5 lab values with 0 copies, 0 base64 in JSONL, and refused 🟢 `PASS` | `9,856 / 10,267` (**96.0%**) | Bare chat kept key notes in short-turn summary probabilistically and sent base64 images inline without durable ledger readback |

---

## Core Architecture

- **Pure-Rust UI-Agnostic Core (`~40k Rust LOC`, 65 files in `src/` as of `v0.7.0`)**: Standalone single binary with zero external `git` binary dependency and zero hidden database lock-in (cases are standard Git repositories; transcripts are append-only out-of-repo JSONL).
- **Decoupled Frontend & Pure HTTP/SSE JSON API**: The clinician-facing UI remains **strictly decoupled from core invariants over open HTTP/SSE JSON APIs (`serve --port 0`)**. Clinical-OS ships a lightweight bundled **Reference CLI** (streaming REPL, headless `-p`, and 0-LLM subcommands), and an independent reference desktop/web workbench — **[Clinical-OS Studio](https://github.com/wangjirong670/Clinical-OS-Studio)** (`Apache-2.0`, Tauri 2 + React, zero core bundling) — is available in its own repository alongside any third-party client.
- **Three Standard Upstream LLM Protocols + Mock**:
  - `openai-chat` (OpenAI Chat Completions & compatible local/cloud servers)
  - `openai-responses` (OpenAI Responses API with `prompt_cache_key`)
  - `anthropic-messages` (Anthropic Messages API with 2–3 stable `cache_control: ephemeral` breakpoints)
  - `mock` (deterministic offline provider for instant verification — a local test provider, not an upstream protocol)
- **Specialty-Agnostic Standard Plugins**: Zero specialty code in the kernel. Drop in any plugin following the minimal standard layout:
  ```text
  <plugins_dir>/<plugin_id>/
  ├── .claude-plugin/plugin.json   # name, version, description, author
  ├── skills/<skill_id>/SKILL.md   # progressive disclosure via read_skill
  ├── sources/                     # read-only ground truth (plugin:<name>/<rel_path>)
  └── .mcp.json                    # external MCP servers (Stdio & Streamable HTTP; human-configured only)
  ```
  Includes a built-in `builtin:plugin-author` meta-skill with type-level write protection preventing models from hand-editing `sources/` or `.mcp.json`.
- **Read-Only Subagent Isolation (`subagent` + `model_profiles`)**: Single synchronous `subagent` primitive running in an isolated context with a type-level read-only tool registry and executor (`ToolAccess::ReadOnly` — physically excludes branch writes, `plugin_author`, recursive `subagent`, and `MainGate`), bounded 24 KiB UTF-8 returns, cancellation propagation, per-tool 300s timeout, and optional `config.json` `model_profiles` for heavy textbook synthesis, multi-year case summaries, and cross-model red-teaming without polluting the main session's Prompt Cache prefix.
- **Thin Pure-Rust MCP Client (`.mcp.json`)**: Zero heavyweight MCP framework dependencies. Discovers global (`<data_dir>/.mcp.json`) and plugin (`<plugin_root>/.mcp.json`) servers over Stdio (8 MiB bounded framing, cross-platform Windows Job Object / Unix process-group zero-orphan cleanup, transparent crash reconnect) and Streamable HTTP (`Mcp-Session-Id`, SSE/JSON responses, handshake retry). Oversized text/image outputs spill out-of-repo to `<data_dir>/mcp_outputs/<sha256>.*` (re-read via `read_attachment` / `view_image`); **MCP outputs are strictly observation-only and never grant 🟢 `PASS`**.
- **Optional Human-Only Preference File (`CLINICIAN.md`)**: Read once at startup/session creation into the immutable static prefix (never hot-reloaded mid-session, never writable by models, never stored in clinical case repos).

---

## 3-Minute Quick Start

### Option A: Zero-Install Prebuilt Binary (Recommended for Clinicians & Evaluators)
Download the standalone single binary (~7–8 MB, no Rust toolchain required) from **[GitHub Releases (Latest)](https://github.com/wangjirong670/Clinical-OS/releases/latest)** (`clinical-os-*-windows-x86_64.zip` or `clinical-os-*-linux-x86_64.tar.gz`), extract it, and run:

```bash
# 1. Offline verification (zero API keys required)
./clinical-os --provider mock -p "[tool-calc] calculate JOA recovery rate" --output-format stream-json

# 2. Launch the interactive Reference CLI REPL
#    Auto-detects DEEPSEEK_API_KEY / OPENAI_API_KEY / ANTHROPIC_API_KEY (or ./.env),
#    loads ~/.clinical-os/config.json, or walks through an optional 3-step setup.
./clinical-os
```

### Option B: Build from Source (Rust Stable)
```bash
git clone https://github.com/wangjirong670/Clinical-OS.git
cd Clinical-OS

# Offline verification with mock provider + calc tool
cargo run --bin clinical-os -- --provider mock -p "[tool-calc] calculate JOA recovery rate" --output-format stream-json

# Launch the interactive REPL
cargo run --bin clinical-os
```

### Try the Three-Light Gate in 60 Seconds
Mount the bundled zero-copyright synthetic guideline (`examples/demo-guideline/`):
```text
/source add ./examples/demo-guideline demo
/case new demo-patient visit-1
```
Then ask the agent to verify the clopidogrel washout window (`Section 1.1`) or renal NSAID threshold (`Section 2.1`), edit `examples/demo-guideline/analgesia_demo.md` on disk, and run `/review` to see real-time TOCTOU `UNVERIFIED` detection in action.

Useful REPL slash commands (Tab-completed):
- `/model probe` — query upstream `/models` and sync real context window & input modalities
- `/source add <dir> [alias]` — mount a persistent read-only reference directory (`source:<alias>/...`)
- `/case new <name> [branch]` — initialize a Git case ledger and open a working branch
- `/review` (`/diff`) — run in-memory dry-run diff + three-light verification + quote context
- `/merge` — inspect the pre-filled proposal card and execute human **Confirm · Record**
- `/timeline` — project current case `main` postings chronologically by `Occurred-At` (separating active vs red-ink reversed records)
- `/copy` & `/export [path]` — copy the latest assistant reply to the clipboard, or export `main` as a deterministic Markdown chart
- `/attach [<file>|clear]` — stage a local file for the next turn (`Ctrl+V` / `Alt+V` captures clipboard images; `@` Tab-completes local, `@primary:`, `@source:`, `@plugin:`, and `@case:` paths)
- `/clinician [edit]` & `/<skill-name>` — view or `$EDITOR`-edit `CLINICIAN.md` (takes effect in a new session), or explicitly invoke a loaded specialty Skill
- `/doctor` — read-only five-group diagnostics (provider `/models`, source mounts, plugin diagnostics, `CLINICIAN.md` snapshot, ledger locks & `main` monotonicity)
- `/compact` — fold early dialogue into a derived view while preserving full JSONL transcripts
- `/mcp [reload]` — inspect configured MCP servers/tools or reload `.mcp.json` for new sessions

### Run the Pure HTTP/SSE JSON API Backend
```bash
# Bind a fixed port (or --port 0 for OS-assigned ephemeral port)
cargo run --bin clinical-os -- serve --port 3000
```

### Zero-LLM Deterministic Subcommands
```bash
cargo run --bin clinical-os -- case list
cargo run --bin clinical-os -- branch list --case <CASE_ID>
cargo run --bin clinical-os -- review --case <CASE_ID> --branch <BRANCH>
cargo run --bin clinical-os -- merge --case <CASE_ID> --branch <BRANCH> --kind visit --occurred-at 2026-12-17 --subject "Follow-up assessment"
cargo run --bin clinical-os -- history --case <CASE_ID>
cargo run --bin clinical-os -- timeline --case <CASE_ID>
cargo run --bin clinical-os -- plugins
cargo run --bin clinical-os -- mcp --json
```

---

## Roadmap

- **`v0.7.0` (Current Release — Open Frontend HTTP/SSE Parity & Multi-Provider Profiles)**: Preserves the frozen core invariants while completing full HTTP/SSE JSON API parity for decoupled desktop/web clients (`timeline`, `export`, branch deletion, source mounts, `doctor`, `clinician`, `mcp reload`, session deletion, local CORS with `x-clinical-session-id`), persistent multi-provider profiles & active switching (plus optional `profile_id` key reuse in `/api/provider/probe`), optional `reasoning_effort` passthrough, extended deterministic `calc` math functions, `case_read` timeline access, `macos-latest` CI/release packaging (experimental/unsigned), and **346 passing offline tests**.
- **`v0.6.0` (Core-Frozen Milestone)**: Feature-complete pure-Rust headless kernel (`gix` ledger, three-light gate, read-only source engine, 3 upstream LLM protocols + offline `mock`, Prompt Cache + `/compact`, standard Plugins + `builtin:plugin-author`, out-of-repo multimodal attachments), **Read-Only Subagent Isolation** (`subagent` + `model_profiles`), **Standard `.mcp.json` MCP Client** (Stdio & Streamable HTTP, zero-orphan containment, out-of-repo `mcp_outputs/` spill), **Deterministic Clinical Timeline** (`timeline` / `/timeline`), low-friction Reference CLI primitives (`/copy`, `/export`, `/attach`, `Ctrl+V`/`Alt+V` clipboard images, `@` four-namespace path completion, `/clinician`, `/doctor`, `/<skill>`), pure HTTP/SSE JSON API, and 313 passing offline tests.
- **Next (Demand-Driven, Keeping the Core Thin)**:
  - **Open Frontend Exploration**: Final clinician-facing UI form (evolved CLI/TUI, native desktop GUI, or multi-client workstation) remains deliberately unfixed and decoupled over the open HTTP/SSE JSON API.
  - **Specialty Plugin & MCP Ecosystem**: Portable community specialty Plugins (`SKILL.md` + read-only `sources/` + external deterministic `.mcp.json` parsers/calculators) while keeping the Rust kernel permanently specialty-agnostic.

---

## License & Commercial Dual Licensing

Copyright (C) 2026 **wangjirong670**.

### 1. Open-Source License (`AGPL-3.0-only`)
The Clinical-OS core runtime, ledger engine, verification gate, CLI, and HTTP/SSE API server in this repository are licensed under the **GNU Affero General Public License v3.0 only** ([`LICENSE`](LICENSE)).

If you modify or host Clinical-OS as a network service (including cloud or hospital SaaS deployments), **Section 13 of AGPL-3.0 requires you to make the complete corresponding source code of your modified version available under AGPL-3.0**.

### 2. Core vs. Studio & Scope Boundaries

> **Author's interpretation — not legal advice.** The Clinical-OS core runtime in this repository is licensed under **AGPL-3.0-only**. The companion [Clinical-OS Studio](https://github.com/wangjirong670/Clinical-OS-Studio) frontend is separately and independently licensed under **Apache-2.0**; Studio bundles **zero core code or binaries** and downloads the core only after the user has reviewed and explicitly accepted the AGPL-3.0 notice. The binding legal terms are the applicable license texts ([`LICENSE`](LICENSE) for this core repository and Studio's own license).

To clarify intent for clinicians, researchers, and ecosystem builders:
- **Outside the intended scope of AGPL-3.0 copyleft (maintainer's view)**: Your clinical case repositories (user data), read-only external medical textbooks/guidelines, standalone specialty Plugins composed of independent text skills/manifests (`SKILL.md`, `plugin.json`, `sources/`), and independent external clients or external MCP servers communicating solely over the documented HTTP/SSE API or standard IPC protocols.
- **Governed by AGPL-3.0**: Any modification, static/dynamic linking, or proprietary wrapper/SaaS redeployment of the Clinical-OS Rust core runtime itself.

### 3. Commercial Dual Licensing
If you are a hospital system, medical software vendor, or enterprise that wishes to integrate, embed, or deploy Clinical-OS in proprietary or closed-source commercial products without AGPL-3.0 copyleft obligations, commercial licensing is available directly from the individual copyright holder (`wangjirong670`). For commercial inquiries, please start a thread in [GitHub Discussions](https://github.com/wangjirong670/Clinical-OS/discussions), open a repository issue, or reach out via the maintainer's GitHub profile (`@wangjirong670`).

See [`CONTRIBUTING.md`](CONTRIBUTING.md) for Contributor License Terms required for core pull requests.

---

## Citation

If you reference Clinical-OS or its architectural invariants in academic work or engineering reports, please cite via [Zenodo](https://doi.org/10.5281/zenodo.25309305) or GitHub's **Cite this repository** button ([`CITATION.cff`](CITATION.cff)):

```bibtex
@software{wangjirong670_clinical_os,
  author  = {wangjirong670},
  title   = {Clinical-OS: An AI-Native Clinical Operating System},
  year    = {2026},
  doi     = {10.5281/zenodo.25309305},
  url     = {https://github.com/wangjirong670/Clinical-OS}
}
```
