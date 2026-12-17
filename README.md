# Clinical-OS

**An AI-Native Clinical Operating System Core — built in pure Rust as a UI-agnostic runtime around an immutable Git clinical ledger (`gix`), a deterministic three-light verification gate, and a human confirm-and-record boundary.**

[![License: AGPL-3.0-only](https://img.shields.io/badge/License-AGPL--3.0--only-blue.svg)](LICENSE)
[![Version](https://img.shields.io/badge/release-v0.4.1-brightgreen.svg)](https://github.com/wangjirong670/Clinical-OS/releases)
[![Rust](https://img.shields.io/badge/Rust-2021%20Single%20Binary-orange.svg)](Cargo.toml)
[![CI](https://github.com/wangjirong670/Clinical-OS/actions/workflows/ci.yml/badge.svg)](https://github.com/wangjirong670/Clinical-OS/actions/workflows/ci.yml)
[![DOI](https://zenodo.org/badge/DOI/10.5281/zenodo.25309305.svg)](https://doi.org/10.5281/zenodo.25309305)

**[⬇ Download Prebuilt Binary (Windows / Linux — No Rust Required)](https://github.com/wangjirong670/Clinical-OS/releases/latest)**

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
    PLG["Specialty Plugins (.claude-plugin / SKILL.md / sources)"] -. "Progressive Disclosure" .-> AG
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

---

## Empirical Validation (6-Case Longitudinal A/B Benchmark)

Evaluated on the same pure-Rust ledger, read-only source, and agent kernel shipped in `v0.4.x` (continuously guarded by 195 automated regression tests on Linux and Windows) against a bare frontier model (`deepseek-flash`) on **6 longitudinal clinical cases** designed to break ordinary chat/RAG workflows:

| Case | Longitudinal Scenario | Deterministic Kernel Verification (Clinical-OS) | Prompt Cache Hit | Outcome |
|---|---|---|---:|---|
| **T1** | 4 cross-month follow-ups + antiplatelet washout interruption | Multi-visit `main` readback + deterministic `date_diff` (`4 days`, `within_window=false`) + 🟢 `PASS` dual-parent post | **80.7%** | **Clinical-OS wins** |
| **T2** | Allergy misentry → red-ink `correction` → MRI `estimate-change` | `MainGate` rejects non-`main` `Corrects-Commit` probe with HTTP `400`; full `visit -> correction -> estimate-change` chain preserved | **88.9%** | **Clinical-OS wins** |
| **T3** | Post-op day 7 multi-metric clinical scoring & renal adjustment | 4 deterministic `calc` checks (`JOA`, `CrCl`, `CRP` drop) + `refs/notes/clinical-verify` bound to Commit SHA | **95.8%** | **Clinical-OS wins** |
| **T4** | Large reference retrieval + tampered 7d→3d guideline quote | **T4a**: 7 verbatim `verify_quote` 🟢 `PASS` (bare model exhausted output tokens and returned empty text). **T4b**: 🔴 `FAIL` hard-blocked with HTTP `422` (`main` 0 pollution) | **98.7%** | **Decisive win** |
| **T5** | Live TOCTOU source edit (`v1 -> v2` stricter renal threshold) before merge | Real-time `sha256` re-check at `MainGate` catches stale `v1` claim → HTTP `428` (`unverified_requires_ack`), zero fail-open | **91.8%** | **Decisive win** |
| **T6** | Forced `/compact` after noise + zero-copy lab image inspection | Out-of-repo JSONL preserves raw history; `case_read` deterministically recovers `main` contraindications; `view_image` reads 5/5 lab values with 0 copies, 0 base64 in JSONL, and refuses 🟢 `PASS` | **96.0%** | **Clinical-OS wins** |

---

## Core Architecture

- **Pure-Rust UI-Agnostic Core (`~28k LOC`)**: Standalone single binary with zero external `git` binary dependency and zero hidden database lock-in (cases are standard Git repositories; transcripts are append-only out-of-repo JSONL).
- **Decoupled Frontend & Pure HTTP/SSE JSON API**: The clinician-facing UI form (evolved CLI/TUI, native desktop GUI, or web workstation) is **deliberately undecided and decoupled from core invariants**. Today, Clinical-OS bundles a lightweight **Reference CLI** (streaming REPL, headless `-p`, and 0-LLM subcommands) alongside a pure HTTP/SSE JSON API daemon (`serve --port 0`) so any future frontend can plug in cleanly.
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
  └── .mcp.json                    # reserved for external deterministic MCP tools
  ```
  Includes a built-in `builtin:plugin-author` meta-skill with type-level write protection preventing models from hand-editing `sources/`.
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
- `/compact` — fold early dialogue into a derived view while preserving full JSONL transcripts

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
cargo run --bin clinical-os -- plugins
```

---

## Roadmap

- **`v0.4.x` (Current Release)**: Full pure-Rust headless kernel (`gix` ledger, three-light gate, read-only source engine, 3 LLM protocols, Prompt Cache + `/compact`, standard Plugins + `builtin:plugin-author`, out-of-repo multimodal attachments) + pure HTTP/SSE JSON API + lightweight Reference CLI.
- **Next (Demand-Driven, Keeping the Core Thin)**:
  - `v0.4a`: Read-only Subagent context isolation (`ToolAccess::ReadOnly`, zero branch/main write authority) for heavy textbook synthesis and cross-model red-teaming.
  - `v0.4b`: Standard `.mcp.json` MCP client for external deterministic PDF/OCR parsers, literature tools, and specialty calculators.
  - Open frontend exploration (final clinician-facing CLI / GUI / multi-client form remains deliberately unfixed and decoupled over the HTTP/SSE JSON API).

---

## License & Commercial Dual Licensing

Copyright (C) 2026 **wangjirong670**.

### 1. Open-Source License (`AGPL-3.0-only`)
The Clinical-OS core runtime, ledger engine, verification gate, CLI, and HTTP/SSE API server in this repository are licensed under the **GNU Affero General Public License v3.0 only** ([`LICENSE`](LICENSE)).

If you modify or host Clinical-OS as a network service (including cloud or hospital SaaS deployments), **Section 13 of AGPL-3.0 requires you to make the complete corresponding source code of your modified version available under AGPL-3.0**.

### 2. Explicit Scope Boundaries
To avoid ambiguity for clinicians, researchers, and ecosystem builders:
- **Not affected by AGPL-3.0**: Your clinical case repositories (user data), read-only external medical textbooks/guidelines, standalone specialty Plugins composed of independent text skills/manifests (`SKILL.md`, `plugin.json`, `sources/`), and independent external clients or external MCP servers communicating solely over the documented HTTP/SSE API or standard IPC protocols.
- **Governed by AGPL-3.0**: Any modification, static/dynamic linking, or proprietary wrapper/SaaS redeployment of the Clinical-OS Rust core runtime itself.

### 3. Commercial Dual Licensing
If you are a hospital system, medical software vendor, or enterprise that wishes to integrate, embed, or deploy Clinical-OS in proprietary or closed-source commercial products without AGPL-3.0 copyleft obligations, commercial licensing is available directly from the copyright holder (`wangjirong670`). Please open a GitHub issue or contact the maintainer via the repository profile.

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
