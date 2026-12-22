# Clinical-OS

**Reference Clinical Distribution #0 built on the pure-Rust universal fact-ledger and thin cognitive kernel [`LuoYin` (落印) `v0.1.3`](https://github.com/wangjirong670/LuoYin) — an immutable Git clinical ledger (`gix`), a deterministic three-light verification gate, clinical dose/formula & audit slots, and a human confirm-and-record boundary.**

[![License: AGPL-3.0-only](https://img.shields.io/badge/License-AGPL--3.0--only-blue.svg)](LICENSE)
[![Version](https://img.shields.io/badge/release-v1.1.0-brightgreen.svg)](https://github.com/wangjirong670/Clinical-OS/releases)
[![Kernel: LuoYin v0.1.3](https://img.shields.io/badge/Kernel-LuoYin%20v0.1.3-blueviolet.svg)](https://github.com/wangjirong670/LuoYin)
[![Rust](https://img.shields.io/badge/Rust-2024%20Single%20Binary-orange.svg)](Cargo.toml)
[![CI](https://github.com/wangjirong670/Clinical-OS/actions/workflows/ci.yml/badge.svg)](https://github.com/wangjirong670/Clinical-OS/actions/workflows/ci.yml)
[![DOI](https://zenodo.org/badge/DOI/10.5281/zenodo.25309305.svg)](https://doi.org/10.5281/zenodo.25309305)

**[⬇ Download Prebuilt Binary (Windows / Linux / macOS — No Rust Required)](https://github.com/wangjirong670/Clinical-OS/releases/latest)** · **[🖥 Companion Desktop & Web UI: Clinical-OS Studio (`Apache-2.0`)](https://github.com/wangjirong670/Clinical-OS-Studio)** · **[📊 Live Eval & Verbatim Traces (`v1.0.0`)](docs/v1.0-live-eval.md)**

[简体中文](README.zh-CN.md) · [Upstream Kernel (`LuoYin`)](https://github.com/wangjirong670/LuoYin) · [First Principles (`AGENTS.md`)](AGENTS.md) · [Invariants (`INVARIANTS.md`)](INVARIANTS.md) · [Security](SECURITY.md) · [Changelog](CHANGELOG.md) · [Contributing & Dual Licensing](CONTRIBUTING.md)

> [!IMPORTANT]
> **Medical & Research Disclaimer**
> Clinical-OS is an **open-source research and clinical-workflow exploration runtime**. It is **NOT** a registered medical device, does **NOT** provide autonomous medical diagnosis or prescribing, and does **NOT** implement legally binding electronic signatures. All clinical decisions and legal accountability remain exclusively with licensed clinicians. The built-in **Confirm · Record** gate records local human review and posting provenance only.

---

## What's New in `v1.0.0`: Mechanism Separated into `LuoYin`, Clinical Distribution Reduced by 89.1%

Starting with **`v1.0.0`** (with the historical self-contained monolith frozen permanently at tag `v0.7.0`), Clinical-OS completes **Linux-style separation of mechanism and policy**:

- **Universal Kernel ([`LuoYin v0.1.3`](https://github.com/wangjirong670/LuoYin))**: Owns all domain-neutral mechanics — pure-Rust `gix` dual-privilege ledger (`BranchHandle` vs `MainGate`), three-light gate + live TOCTOU SHA-256 re-check, `VerifyQuote`/`Calc`/`DateDiff`, Prompt Cache agent loop + session-wide usage telemetry & dedicated compaction helper routing, 3 standard LLM wire protocols (`openai-chat`, `openai-responses`, `anthropic-messages`) + `mock`, runtime provider profiles, `.claude-plugin` write guards, read-only `subagent`, and optional MCP observation bus.
- **Clinical-OS `v1.1.0` (Reference Clinical Distribution #0)**: Maintains strictly thin clinical distribution concerns over `LuoYin` (dropped from **55,753 Rust LOC / 83 files** in `v0.7.0` to a thin clinical assembly + slots layer):
  1. **Clinical Assembly (`src/distro/profile.rs`, `src/distro/server.rs`)**: Pre-wired `CLINICIAN.md` human-only preference snapshot, `enable_plugin_author = true`, and read-only five-group `GET /api/doctor` diagnostics layered cleanly over `luoyin_daemon::build_router()`.
  2. **Kernel Slot 1 — `clinical_dose_unit` & `clinical_formulas` (`src/distro/evaluators.rs`, `src/distro/formulas.rs`)**: Cross-specialty deterministic math evaluators — `clinical_dose_unit` (`unit_convert` across `ng/mcg/mg/g/kg` & `uL/mL/L`, `weight_dose` `weight_kg × dose_per_kg × doses_per_day`) and `clinical_formulas` (`bmi`, `bsa_mosteller`, `crcl_cockcroft_gault`, `egfr_ckd_epi_2021` with `mg/dL` & `umol/L` conversion) — both anchored with live `source_sha256` TOCTOU checks. Never fail open on missing fields or unknown units (`UNVERIFIED`); hard-block mismatched results (`FAIL`). Also ships a ready-to-import zero-copyright sample plugin in [`examples/demo-clinical-plugin/`](examples/demo-clinical-plugin/README.md).
  3. **Kernel Slot 2 — `ClinicalGatePolicy` (`src/distro/policy.rs`)**: LSM-style restrict-only policy running strictly after kernel physical invariants pass — validates `X-Clinical-Encounter` (`outpatient | follow-up | inpatient | emergency | consultation`) and requires non-empty objective rationale in commit `body` for every red-ink reversal (`Posting-Kind: correction`).
  4. **Clinician Low-Friction Reference CLI (`src/cli/*`)**: Streaming REPL, `@` four-namespace Tab completion, `Ctrl+V`/`Alt+V` clipboard PNG capture, `/attach`, `/copy`, `/export`, `/case`, `/branch`, `/review`, `/merge`, `/timeline`, `/model`, `/source`, `/clinician`, `/doctor`, `/mcp`, `/<skill>`, headless `-p`, and 0-LLM subcommands.

```text
Clinical-OS Studio / Any Decoupled Frontend
        │  HTTP/SSE JSON API (/api/ledgers/*, /api/chat, /api/provider/*, /api/doctor)
        ▼
┌─────────────────────────────────────────────────────────────────────────┐
│  clinical-os v1.1.0 Single Binary (Reference Clinical Distribution #0)  │
│  ├── Clinical Assembly (src/distro/profile.rs, server.rs)               │
│  │     CLINICIAN.md · enable_plugin_author=true · GET /api/doctor       │
│  ├── Kernel Slot 1 (src/distro/evaluators.rs, formulas.rs)              │
│  │     clinical_dose_unit · clinical_formulas (BMI/BSA/CrCl/eGFR 2021)  │
│  ├── Kernel Slot 2 (src/distro/policy.rs)                               │
│  │     ClinicalGatePolicy (X-Clinical-Encounter + correction rationale) │
│  └── Clinician Reference CLI (src/cli/*)                                │
│        REPL · @-complete · Ctrl+V/Alt+V PNG · /attach · /doctor         │
└────────────────────────────────────┬────────────────────────────────────┘
                                     │ Cargo Git Dependency (tag = "v0.1.3")
                                     ▼
          LuoYin Kernel (luoyin-daemon ⊃ luoyin-runtime ⊃ luoyin-ledger)
```

---

## Live End-to-End Evaluation (`v0.7.0` vs `v1.0.0` · Cloud & 100% Local Offline)

> **Full Verbatim Archive**: See **[`docs/v1.0-live-eval.md`](docs/v1.0-live-eval.md)** ([中文版](docs/v1.0-live-eval.zh-CN.md)) and raw privacy-scrubbed JSON artifacts in **[`docs/eval/v1.0/`](docs/eval/v1.0/)** for the exact primary source, prompts, full reasoning traces, tool call chains, generated `rx_plan.md` drafts, full assistant replies, native `git notes --ref=verify show main^2` payloads, `ClinicalGatePolicy` rejection responses, and `git log --first-parent` history.

Executed on `2026-12-21` against an identical synthetic pediatric medication fixture (`lab_and_orders.txt`, SHA-256 `1e202ad1…fbb775`: 20 kg child, amoxicillin `15 mg/kg` TID → `0.3 g/dose`, `0.9 g/day`; levothyroxine `250 mcg` → `0.25 mg`; lab-to-visit interval `20 days`):

| Metric | `v0.7.0` Cloud (Monolith) | `v1.0.0` Cloud (`LuoYin v0.1.1`) | `v1.0.0` Local Offline (`LuoYin v0.1.1`) |
|---|---|---|---|
| **Distro Rust Codebase** | `83` files / `55,753` LOC | **`18` files / `6,090` LOC (-89.1%)** | **`18` files / `6,090` LOC (-89.1%)** |
| **Model & Runtime** | `deepseek-flash` (Cloud) | `deepseek-flash` (Cloud) | `qwen4-35b-a3b-compact` (**100% Offline** Local Strata) |
| **Headless Boot Latency** | `106 ms` | **`58 ms` (-45.3%)** | **`61 ms`** |
| **End-to-End Duration** | `18.58 s` | **`15.39 s` (-17.2%)** | `180.16 s` (5 turns, `27.7–31.3 tok/s`, zero drops) |
| **Tool Calls / Errors** | `14` / `0` | **`13` / `0`** (`ledger_propose` 1/1) | **`10` / `0`** (`ledger_propose` 1/1) |
| **Total Input Tokens** | `61,305` | **`38,163` (-37.7%)** | `21,906` |
| **Prompt Cache Hit Rate** | `80.8%` (`49,536`) | **`92.6%` (`35,328`)** | N/A (not reported by local Strata) |
| **Deterministic `VerifyReport`** | 🟢 `PASS` (`9/9`, generic `calc`) | **🟢 `PASS` (`6/6`, 2× Slot 1 live SHA)** | **🟡 `UNVERIFIED` (`5 PASS / 1 UNVERIFIED / 0 FAIL`)** |
| **Slot 2 Gate & Native `git notes`** | *(legacy)* | **✅ 4/4 policy checks + `git notes` OK** | **✅ 4/4 policy checks + `git notes` OK** |

### Two Representative Verbatim Findings from the Live Runs

1. **Cloud `deepseek-flash` (`v1.0.0`) — 🟢 `PASS 6/6` and Unprompted Pediatric Scope Note**  
   All 6 deterministic claims (`3× verify_quote`, `2× clinical_dose_unit` anchored to live `source_sha256`, `1× date_diff`) passed on the first call. Without any hardcoded pediatric rule in the kernel, the model noted in Section 4 of its reply:
   > *"250 mcg 左甲状腺素为**成人参考替代剂量**，用于体重 20 kg 患儿时需按儿科内分泌方案另行评估——本次仅完成单位换算，**未**做儿科剂量适宜性判断。"*
2. **Local Offline `qwen4-35b-a3b-compact` (`v1.0.0`) — 🟡 Deterministic Slot 1 Rejects Omitted Parameters (No Fail-Open)**  
   Running 100% offline over 5 consecutive ReAct turns on Windows Strata (`HTTP/1.0`, validating `LuoYin v0.1.1`'s trailing TCP `RST` handling), the model labeled its draft and summary *"核对结果（全部 deterministic PASS）"* — yet omitted the required `dose_unit` field when submitting its `weight_dose` claim. Rather than assuming a default unit of `"mg"`, `clinical_dose_unit` returned **`UNVERIFIED`** and persisted the exact diagnostic in native `git notes --ref=verify show main^2`:
   ```json
   {
     "spec_id": "dose-check-amoxicillin",
     "kind": "custom",
     "status": "UNVERIFIED",
     "detail": "clinical_dose_unit 参数不完整或格式无效: missing field `dose_unit`"
   }
   ```

---

## Three Non-Negotiable Architectural Invariants

```mermaid
flowchart LR
    U["Clinician (Physical Sensing & Authority)"] --> REPL["Decoupled Frontend (Reference CLI / Clinical-OS Studio) via HTTP+SSE API"]
    REPL --> AG["LuoYin Agent Loop (BTreeMap Tools + Prompt Cache)"]
    SRC["Read-Only External Sources (Live sha256)"] -. "search / read / verify_quote" .-> AG
    PLG["Specialty Plugins (.claude-plugin / SKILL.md / sources / .mcp.json)"] -. "Progressive Disclosure + MCP" .-> AG
    AG -- "BranchHandle (Type-Level: Cannot Write main)" --> WB["Working Branch (100% Open, Template-Free)"]
    WB --> GATE{"Deterministic Three-Light Gate + Slot 1 clinical_dose_unit"}
    GATE -- "RED: FAIL (HTTP 422 Hard Block)" --> WB
    GATE -- "YELLOW: UNVERIFIED (HTTP 428 Ack Required) / Pure Note" --> MG["MainGate + Slot 2 ClinicalGatePolicy (Human Confirm · Record)"]
    GATE -- "GREEN: PASS (Verbatim Quote / Exact Math)" --> MG
    MG -- "Dual-Parent Commit + gix CAS Lock + refs/notes/verify" --> MAIN["Immutable main Ledger (entry / estimate-change / correction)"]
```

### 1. Models Never Write Clinical Truth (`BranchHandle` vs `MainGate`)
- **Type-level authority separation**: Every ledger is a standard Git repository driven natively in-process by pure-Rust [`gix`](https://github.com/GitoxideLabs/gitoxide) via `luoyin-ledger` (`gix` itself uses zero network features and zero external `git` CLI; pure ODB + in-memory dry-run overlay).
- The AI runtime only ever receives a `BranchHandle` — **it is structurally impossible in Rust's type system for any model tool to write `refs/heads/main`**.
- Working branches are **100% open** (no forced JSON templates, no proprietary note syntax, no step limits). The sole irreversible action is a human-confirmed `MainGate` merge into `main`.

### 2. Deterministic Three-Light Verification Gate (`PASS` / `UNVERIFIED` / `FAIL`)
- **Code judges objective facts; models never self-certify**: Only deterministic Rust code (`verify_quote`, `calc`, `date_diff`, and Slot 1 `clinical_dose_unit`) evaluates verbatim quotes against live-disk sources (with real-time `sha256` TOCTOU verification) and recomputes formulas/doses/time windows.
- **🔴 `FAIL` (Hard Block — HTTP `422`)**: Deterministic falsification physically blocks merging into `main` even when override flags are passed.
- **🟡 `UNVERIFIED` (Never Fail-Open — HTTP `428`)**: Missing sources, modified files, missing evaluator parameters, or stale claim snapshots trigger a yellow warning requiring explicit human acknowledgement. Pure clinical notes with 0 machine-checked claims honestly record `UNVERIFIED` while sparing clinicians checkbox fatigue.
- **🟢 `PASS` (Anti Green-Light Numbness)**: Passes cleanly while automatically rendering surrounding source context lines.
- **Multimodal & MCP red line**: Images, dialogue attachments, and external MCP outputs are stored out-of-repo and are **observation-only — they never grant a 🟢 `PASS`**.
- **Zero file-tree pollution**: Verification reports attach to `<merge_commit>^2` via native `gix` notes (`refs/notes/verify`).

### 3. Human Confirm · Record & Accounting Trichotomy
- **AI drafts, human confirms and records**: `MainGate` advances `refs/heads/main` with a mandatory dual-parent merge commit guarded by `gix` CAS reference locks and `ledger.lastKnownMain` monotonicity checks.
- **Accounting trichotomy (`Posting-Kind`) + Clinical Encounter**:
  - `entry` — normal clinical occurrence or natural disease evolution (with optional validated `X-Clinical-Encounter: outpatient | follow-up | inpatient | emergency | consultation`);
  - `estimate-change` — updated clinical judgment from new evidence (prospective);
  - `correction` — red-ink reversal citing a verified `main` first-parent commit (`Corrects-Commit`) with mandatory objective rationale in commit `body` enforced by `ClinicalGatePolicy`; prior history is permanently preserved.
- **Bi-temporal separation**: Clinical occurrence time (`Occurred-At`) is explicitly separated from posting confirmation time (`Confirmed-At`).

---

## Red-Light Hard Block & Historical Exploratory Stress Evaluation

![Clinical-OS deterministic red-light hard block schematic (HTTP 422 / CLI Exit 3)](docs/assets/red-light-gate-diagram.png)

<details>
<summary><strong>Inspect verbatim HTTP 422 red-light hard-block payload (<code>examples/demo-guideline/analgesia_demo.md</code>)</strong></summary>

> Captured verbatim against `examples/demo-guideline/analgesia_demo.md` (`HTTP/1.1 422 Unprocessable Entity`; in `v1.0.0`, the equivalent route is `POST /api/ledgers/{id}/branches/{branch}/merge`):

```json
{
  "code": "verification_failed_blocked",
  "error": "红灯阻断（FAIL）：确定性校验存在错误，禁止合入 main（FAIL (pass=1, unverified=0, fail=1)）",
  "ok": false,
  "report": {
    "branch_head": "e9e5f7400d3df0a7d2e7a55650a7018084547ae0",
    "claims_stale": false,
    "fail_count": 1,
    "overall_status": "FAIL",
    "pass_count": 1,
    "unverified_count": 0,
    "results": [
      {
        "spec_id": "q-renal",
        "kind": "verify_quote",
        "status": "PASS",
        "detail": "引文核验通过：匹配 'analgesia_demo.md' 第 13-13 行"
      },
      {
        "spec_id": "q-clopidogrel",
        "kind": "verify_quote",
        "status": "FAIL",
        "detail": "引文与源文件 'analgesia_demo.md' 不符：第 7 行附近最长匹配 52 个字符后出现差异（引文='ast **3 full calen' vs 原文='ast **7 full calen'）；请调用 read_source 拷贝精确原文重验"
      }
    ]
  }
}
```
</details>

<details>
<summary><strong>Historical Exploratory Stress Evaluation (6 Longitudinal Cases, <code>v0.4.x</code>–<code>v0.7.x</code> Monolith Archive)</strong></summary>

> Executed `2026-12-16` with `deepseek-flash` on the historical self-contained core (`v0.4.x`–`v0.7.x`, whose ledger/verification invariants were extracted verbatim into `LuoYin`):

| Case | Longitudinal Stress Scenario | Observed Kernel Behavior | Prompt Cache (`read / in`) | Observed Contrast (vs Bare Model) |
|---|---|---|---:|---|
| **T1** | 4 cross-month follow-ups + antiplatelet washout | Multi-visit `main` readback + `date_diff` (`4 days`, `within_window=false`) + 🟢 `PASS` | `44,032 / 54,582` (**80.7%**) | Bare model lacked durable cross-session ledger and posting gate |
| **T2** | Allergy misentry → `correction` → `estimate-change` | Non-`main` `Corrects-Commit` probe rejected (`HTTP 400`); full immutable chain preserved | `24,576 / 27,640` (**88.9%**) | Bare model could not enforce immutable history or reversal target validation |
| **T3** | Post-op day 7 multi-metric scoring & renal adjustment | 4 deterministic `calc` checks (`JOA`, `CrCl`, `CRP`) bound to Commit SHA via Git Notes | `7,040 / 7,352` (**95.8%**) | Bare model computed in prose without commit-bound verification proof |
| **T4** | Large textbook retrieval (T4a) + 7d→3d tamper (T4b) | **T4a**: 7× `verify_quote` 🟢 `PASS`; **T4b**: 🔴 `FAIL` hard-blocked (`HTTP 422`) | `80,000 / 81,022` (**98.7%**) | **T4a**: bare model hit 4,096 output cap with empty `""`; **T4b**: no physical block |
| **T5** | Live TOCTOU source edit (`v1 -> v2`) before merge | Real-time `sha256` re-check caught stale claim → `HTTP 428` (`unverified_requires_ack`) | `32,256 / 35,147` (**91.8%**) | Bare chat could not detect out-of-band disk edits |
| **T6** | Forced `/compact` + zero-copy lab image inspection | Out-of-repo JSONL preserved raw history; `view_image` read 5/5 values, 0 base64, refused 🟢 `PASS` | `9,856 / 10,267` (**96.0%**) | Bare chat sent inline base64 without durable ledger readback |
</details>

---

## 3-Minute Quick Start

> **Prerequisites**: For building from source, Rust `>= 1.95` (`edition = "2024"`). Prebuilt binaries require zero runtime dependencies.

### Option A: Zero-Install Prebuilt Binary
Download the standalone single binary from **[GitHub Releases (Latest)](https://github.com/wangjirong670/Clinical-OS/releases/latest)** (`windows-x86_64`, `linux-x86_64`, or `darwin-aarch64`), extract it, and run:

```bash
# 1. Five-group read-only diagnostics (creates zero directories, leaks zero secrets)
./clinical-os --data-dir ./clinical-data --provider mock doctor --json

# 2. Offline verification (zero API keys required)
./clinical-os --data-dir ./clinical-data --provider mock -p "hello clinical-os" --output-format json

# 3. Launch the interactive Reference CLI REPL
./clinical-os
```

### Option B: Build from Source (`Rust >= 1.95`)
```bash
git clone https://github.com/wangjirong670/Clinical-OS.git
cd Clinical-OS

cargo clippy --locked --all-targets -- -D warnings
cargo test --locked

# Launch the headless HTTP/SSE JSON API backend (--port 0 allocates an ephemeral port)
cargo run --bin clinical-os -- serve --port 0 --data-dir ./clinical-data
```

### Try the Three-Light Gate in 60 Seconds
Mount the bundled zero-copyright synthetic guideline (`examples/demo-guideline/`):
```text
/source add ./examples/demo-guideline demo
/case new demo-patient visit-1
```
Ask the agent to verify the clopidogrel washout window (`Section 1.1`) or renal NSAID threshold (`Section 2.1`), edit `examples/demo-guideline/analgesia_demo.md` on disk, and run `/review` to observe live TOCTOU `UNVERIFIED` detection.

### Zero-LLM Deterministic Subcommands
```bash
cargo run --bin clinical-os -- doctor --json
cargo run --bin clinical-os -- case list
cargo run --bin clinical-os -- branch list --case <LEDGER_ID>
cargo run --bin clinical-os -- review --case <LEDGER_ID> --branch <BRANCH>
cargo run --bin clinical-os -- merge --case <LEDGER_ID> --branch <BRANCH> --kind entry --encounter outpatient --occurred-at 2026-12-21 --subject "Follow-up assessment"
cargo run --bin clinical-os -- history --case <LEDGER_ID>
cargo run --bin clinical-os -- timeline --case <LEDGER_ID>
cargo run --bin clinical-os -- mcp --json
```

---

## `Clinical-OS Studio` & External Client Migration (`v0.7.0 → v1.0.0`)

`v1.0.0` adopts the frozen [`LuoYin`](https://github.com/wangjirong670/LuoYin) on-disk ABI and HTTP/SSE routes (`/api/health`, `/api/workspace/status`, `/api/doctor`, `/api/provider/*`, `/api/chat`, `/api/reset`, `/api/sessions/*`, `/api/sources/*`, `/api/attachments/*`, and `/api/mcp/reload` remain unchanged):

| Capability | `v0.7.0` Legacy Route / Field | `v1.0.0` (`LuoYin` Standard) |
|---|---|---|
| List / Create Ledgers | `GET/POST /api/cases` (`case_id`) | `GET/POST /api/ledgers` (`ledger_id`) |
| Detail / Timeline / Export | `/api/cases/{case_id}[/timeline\|/export]` | `/api/ledgers/{ledger_id}[/timeline\|/export]` |
| Read Native Git Verification Note | *(new)* | `GET /api/ledgers/{ledger_id}/notes/{commit_oid}` |
| Branches / Files / Diff / Proposal | `/api/cases/{case_id}/branches/...` | `/api/ledgers/{ledger_id}/branches/...` (incl. `diff` & `PUT .../proposal`) |
| Dry-Run Preview & Confirm · Record | `/api/cases/{case_id}/branches/{b}/preview\|merge` | `/api/ledgers/{ledger_id}/branches/{b}/preview\|merge` |
| Posting Kind & Encounter Trailer | `kind: "visit" \| "estimate-change" \| "correction"` | `kind: "entry" \| "estimate-change" \| "correction"` + optional `extra_trailers: [["X-Clinical-Encounter", "..."]]` |
| Clinician Preference File | `GET/PUT /api/clinician` | `GET/PUT /api/operator` (backed by `CLINICIAN.md`) |
| `/api/chat` Bound Context | `case_id` | `ledger_id` |
| Native Git Notes Ref | `refs/notes/clinical-verify` | `refs/notes/verify` (anchored on `<merge_commit>^2`) |

---

## License & Commercial Dual Licensing

Copyright (C) 2026 **wangjirong670**.

### 1. Open-Source License (`AGPL-3.0-only`)
The Clinical-OS distribution, clinical slots, CLI, and HTTP/SSE API server in this repository — together with its upstream [`LuoYin`](https://github.com/wangjirong670/LuoYin) kernel — are licensed under the **GNU Affero General Public License v3.0 only** ([`LICENSE`](LICENSE)).

If you modify or host Clinical-OS as a network service (including cloud or hospital SaaS deployments), **Section 13 of AGPL-3.0 requires you to make the complete corresponding source code of your modified version available under AGPL-3.0**.

### 2. Core vs. Studio & Scope Boundaries

> **Author's interpretation — not legal advice.** The Clinical-OS runtime in this repository is licensed under **AGPL-3.0-only**. The companion [Clinical-OS Studio](https://github.com/wangjirong670/Clinical-OS-Studio) frontend is separately and independently licensed under **Apache-2.0**; Studio bundles **zero core code or binaries** and downloads the core only after the user has reviewed and explicitly accepted the AGPL-3.0 notice. The binding legal terms are the applicable license texts ([`LICENSE`](LICENSE) for this core repository and Studio's own license).

To clarify intent for clinicians, researchers, and ecosystem builders:
- **Outside the intended scope of AGPL-3.0 copyleft (maintainer's view)**: Your clinical case repositories (user data), read-only external medical textbooks/guidelines, standalone specialty Plugins composed of independent text skills/manifests (`SKILL.md`, `plugin.json`, `sources/`), and independent external clients or external MCP servers communicating solely over the documented HTTP/SSE API or standard IPC protocols.
- **Governed by AGPL-3.0**: Any modification, static/dynamic linking, or proprietary wrapper/SaaS redeployment of Clinical-OS or the embedded `LuoYin` Rust runtime itself.

### 3. Commercial Dual Licensing
If you are a hospital system, medical software vendor, or enterprise that wishes to integrate, embed, or deploy Clinical-OS in proprietary or closed-source commercial products without AGPL-3.0 copyleft obligations, commercial licensing is available directly from the individual copyright holder (`wangjirong670`). For commercial inquiries, please start a thread in [GitHub Discussions](https://github.com/wangjirong670/Clinical-OS/discussions), open a repository issue, or reach out via the maintainer's GitHub profile (`@wangjirong670`).

See [`CONTRIBUTING.md`](CONTRIBUTING.md) for Contributor License Terms required for pull requests.

---

## Citation

If you reference Clinical-OS or its architectural invariants in academic work or engineering reports, please cite via [Zenodo](https://doi.org/10.5281/zenodo.25309305) or GitHub's **Cite this repository** button ([`CITATION.cff`](CITATION.cff)):

```bibtex
@software{wangjirong670_clinical_os,
  author  = {wangjirong670},
  title   = {Clinical-OS: An AI-Native Clinical Operating System},
  year    = {2026},
  version = {1.0.0},
  doi     = {10.5281/zenodo.25309305},
  url     = {https://github.com/wangjirong670/Clinical-OS}
}
```
