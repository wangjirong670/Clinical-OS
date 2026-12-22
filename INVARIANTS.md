# Clinical-OS · Architectural Invariants & Runtime Foundation

[简体中文](INVARIANTS.zh-CN.md) · [README](README.md) · [First Principles (`AGENTS.md`)](AGENTS.md)

> **Parent Charter**: This specification is subordinate to [`AGENTS.md`](AGENTS.md) (Intelligence as a Utility · Human-AI Bandwidth Inversion · Native Reconstruction of Production Relations).
>
> **Research-Stage Boundary**: Clinical-OS is **not** a registered medical device, does **not** build an identity/PKI authentication system, and does **not** provide legally binding electronic signatures. All copy across code and documentation **strictly avoids "electronic signature" or "legal sign-off"** and uses **Confirm · Record** uniformly.

---

## 1. Three Non-Negotiable Architectural Invariants

### Invariant 1: Models Never Write Clinical Truth (Protected `main` + Open Working Branches)

Authority follows **Git branch boundaries**, never static format locks imposed on the AI runtime:

| Boundary | Who Can Write | Semantics |
|---|---|---|
| **Read-Only Ground Truth** (guidelines, consensus docs, textbooks, human-supplied references) | Humans only (in-place read-only) | Read-only by default; never copied into case repos |
| **Working Branch** (any non-`main` branch) | AI runtime & humans (100% open) | Free iteration: arbitrary edits, multiple commits, branch-local rewind, parallel hypotheses, discard anytime |
| **`main` Ledger** (single clinical source of truth) | Humans only via `MainGate`; type-level impossible for models | Immutable, append-only, never rewritten or rolled back |

- **Branch isolation & open drafting**: Any task writing or editing case state executes on a non-`main` branch; pure Q&A or study requires no branch. The runtime may create cases and open working branches via workspace tools (`main` remains type-level unwritable and `MainGate` is never exposed to models). Inside a working branch, **structure is 100% open — zero forced directory layouts, templates, or JSON note forms**.
- **Type-level authority separation**: Internally, the kernel strictly splits `BranchHandle` (handed to the agent runtime and tools; exposes no method capable of mutating `refs/heads/main`) from `MainGate` (invoked solely upon explicit human **Confirm · Record**).
- **Single irreversible action**: The only irreversible state transition in the entire system is a human-confirmed `MainGate` posting into `main`.

### Invariant 2: Facts Require an Objective Verification Loop (Deterministic Three-Light Gate)

- **Zero clinical file pollution**: Notes inside working branches remain clean plain text / Markdown. Clinical-OS never invents proprietary inline syntax or drops verification sidecars into the clinical tree; verification reports bind directly to the branch HEAD Commit SHA (any new commit automatically invalidates stale checks).
- **Boundary of objective evidence**: Anything independently checkable by deterministic code qualifies as objective evidence (verbatim quote matching, deterministic formula evaluation, calendar time-window arithmetic; **titles, URLs, or guideline names alone are not evidence**). **Multimodal red line**: images, scans, and dialogue attachments are strictly **observation-only for the AI model and never grant a 🟢 `PASS`**; only deterministic text extractions anchored to the original file's `sha256` may enter `verify_quote`.
- **Deterministic code is the sole judge**: Only deterministic Rust code computes `PASS / UNVERIFIED / FAIL`. Models call verification tools and never self-certify. **Never use regex or keyword matching to guess claims in free prose.** Missing sources, modified disk hashes (TOCTOU), or unverified claims honestly report `UNVERIFIED` — **never fail open to `PASS`**.
- **Current claim snapshot only**: `verify_quote`, `calc`, and `date_diff` are pure read-only queries with zero hidden side effects. Claims to be verified are stored as pure-value snapshots in the working branch's out-of-tree merge proposal (`proposal.claims` + `declared_at_head`), declared via `ledger_propose`. Pre-merge preview and `MainGate` recompute checks strictly from the current `proposal.claims` against live files on disk (missing or empty `claims` = 0 checks), with zero silent collapsing. If non-empty `claims` were declared at an older branch HEAD without refresh, they are marked stale: any `FAIL` still triggers 🔴 hard block; otherwise the report honestly yields 🟡 `UNVERIFIED` (requiring refresh or explicit acknowledgement).
- **Three-light gate policy**:
  - **🟢 `PASS`**: All machine-checked claims pass deterministically → cleared for human confirmation.
  - **🟡 `UNVERIFIED`** (split into two classes to prevent alert fatigue):
    1. **Invalidated / Missing / Modified / Stale (`unverified > 0`)**: Raises a yellow warning (`HTTP 428`), requiring explicit human acknowledgement (`acknowledge_unverified: true` / `--ack-unverified`) to proceed;
    2. **⚪ Pure clinical note (`0/0/0`, zero machine-checked claims)**: Honestly recorded in the ledger as `UNVERIFIED` (never disguised as 🟢 `PASS`), while skipping the routine warning checkbox so clinicians do not suffer yellow-light numbness.
  - **🔴 `FAIL`**: Deterministic falsification (e.g., mismatched quote byte/character or wrong formula result) → **physically hard-blocked from entering `main`** (`HTTP 422` / CLI exit code `3`, enforced even when override flags are `true`). The claim must be fixed and re-verified or withdrawn on the working branch.
- **Guarding against green-light numbness**: `PASS` proves only verbatim source match or arithmetic consistency — never clinical appropriateness or absence of cherry-picking. Review surfaces automatically display surrounding source context lines alongside every passing quote.

### Invariant 3: Only Humans Confirm · Record and Post (Accounting Trichotomy + Immutability)

- **Provenance definition**: Local OS account / operator identifier + posting timestamp + content hash — local review provenance only, not a legal signature.
- **AI drafts, human confirms**: At branch wrap-up, the model drafts a structured merge proposal (summary and posting metadata); the clinician reviews high-signal **diff + three-light verification report + pre-filled proposal**, adjusts if needed, and executes **Confirm · Record**.
- **Dual-parent merge + CAS reference lock**: `MainGate` advances `refs/heads/main` exclusively via a dual-parent merge commit (so `main`'s first-parent lineage maps 1-to-1 to human posting events without draft noise) guarded by a `gix` compare-and-swap lock (`PreviousValue::MustExistAndMatch(current_main_id)`). History rewriting and rollbacks are forbidden.
- **Accounting trichotomy (`Posting-Kind`, modeled on IAS 8 / CAS 28)**:
  - **`entry`**: Normal clinical encounter or natural disease progression (optionally annotated with validated `X-Clinical-Encounter: outpatient | follow-up | inpatient | emergency | consultation`).
  - **`estimate-change`**: Updated clinical judgment based on new findings or evidence (prospective; does not invalidate prior reasoning).
  - **`correction`**: Prior-period error reversal (red-ink entry); must cite a verified `main` first-parent commit via `Corrects-Commit` and include a non-empty objective rationale in commit `body` (enforced by `ClinicalGatePolicy`). Original erroneous records remain permanently preserved in `main`.
- **Bi-temporal separation**: Clinical occurrence time (`Occurred-At`) is explicitly separated from posting confirmation time (`Confirmed-At`) so delayed documentation never distorts washout or postoperative time windows.

> **Explicitly NOT Invariants (Free to Evolve)**: Specific UI/frontend form (CLI, GUI, web, or multi-client), directory naming, performance optimizations, and internal text organization inside working branches.

---

## 2. Core Runtime & Data Foundation

### A. Case Repositories (Pure-Rust `gix`) & Out-of-Repo Transcript Store

| Location | Nature |
|---|---|
| **Case Repository (`gix`-native)** | Embedded in-process via pure-Rust **`gix`** (`default-features = false` — zero network features on `gix`, zero C toolchain, zero external `git` CLI dependency; persists as standard Git repositories with zero proprietary lock-in). `main` holds the immutable ledger; working branches carry open drafts. |
| **Out-of-Repo Transcript Store** | Complete dialogue streams, reasoning traces (`reasoning_content`), and raw tool trajectories are stored as append-only `jsonl` outside the case repo under the app data directory — **never committed into the clinical file tree**. Indexed by a stable repo ID (survives moves/renames); merge commits attach only a `Session-Ref` trailer pointer. |

- **Pure ODB & in-memory dry-run**: Branch reads/writes, preview diffs, and merge checks operate purely via `gix` ODB primitives (`edit_tree` / `merge_commits`) with an in-memory object overlay (`enable_object_memory`), leaving working directories untouched and producing zero dangling objects.
- **Verification report storage**: Stored in native `gix` notes (`refs/notes/verify`) anchored on the proposal branch HEAD (`<merge_commit>^2`), with zero note-tree pollution.
- **Posting metadata trailers**: Written as standard Git commit trailers (`Posting-Kind`, `Occurred-At`, `Corrects-Commit`, `Confirmed-By`, `Confirmed-At`, `Verified-Summary`, `Verified-Report-Sha256`, `Session-Ref`, plus downstream `X-Clinical-Encounter`).
- **Post-merge branch cleanup**: Because dual-parent merges permanently anchor branch history via the second parent, merged working branch refs are deleted by default to keep active branch lists clean.

### B. In-Place Read-Only Ground-Truth Engine

- External reference documents stay **in place** (mounted as read-only source directories) and are never copied into case repos; the runtime indexes and verifies them by `(relative path, live sha256)`.
- Models use `search_source` and `read_source` to retrieve context autonomously, then verify via deterministic `verify_quote`; **recall belongs to the model, never static keyword tables**.
- Quote comparison applies **minimal normalization only** (tolerating hard line wraps and collapsed whitespace — never aggressive punctuation or full/half-width fuzzy matching).
- Missing files, moved paths, or disk hash changes (TOCTOU) immediately yield `UNVERIFIED`; staleness never fails silently.
- Verification proves only that a quote appears verbatim in the source file — it **does not endorse the clinical truth of the source itself**.

### C. Specialty-Agnostic Kernel, Standard Plugins & Clinician Preference File

- **Permanently specialty-agnostic kernel**: The OS core maintains only the generic clinical ledger, three-light gate, read-only source engine, and tool loop — zero specialty hardcoding and zero heavyweight PDF/OCR monoliths baked into the kernel.
- **Standard Plugin layout**: Specialty capabilities plug in as portable directories following a minimal open plugin specification:
  - Manifest: `.claude-plugin/plugin.json` (minimal fields: `name`, `version`, `description`, `author`);
  - Skills: `skills/<name>/SKILL.md` (lenient frontmatter parsing with progressive disclosure: only a short, stably sorted index enters the static prefix; bodies load on demand via `read_skill`);
  - Ground truth: `sources/` auto-mounts read-only as `plugin:<name>/<rel_path>`;
  - External tools: `.mcp.json` mounts external MCP servers (Stdio and Streamable HTTP); oversized outputs spill to out-of-repo `mcp_outputs/` and **never enter `sources/` or the `verify_quote` 🟢 `PASS` domain**.
- **Built-in `builtin:plugin-author` meta-skill**: Enables creating or updating plugins via the type-guarded `plugin_author` tool. **Hard red line**: `write_file` refuses any write into `sources/` or `.mcp.json`; ground-truth text entering `sources/` must go through `import_source`, which performs a byte-exact copy from disk and anchors its `sha256`, while `.mcp.json` is strictly human-configured.
- **Optional human-only preference file (`CLINICIAN.md`)**: A single optional Markdown file at the data-dir root (**human-written, model read-only**, preferences only — never patient facts). Snapshotted once into the immutable static prefix at startup/session creation; hot-reloading mid-session and model auto-writes are forbidden.

### D. Long-Horizon Agent Loop & Prompt Cache Discipline

- **Static-prefix law**: The shared prefix (`system` + optional `CLINICIAN.md` + `BTreeMap`-ordered tool definitions + stably sorted Skill summary index) is immutable across turns; dynamic timestamps, shifting HEAD SHAs, and full Skill bodies never enter the static prefix. Normal turns append strictly at the tail; only `normalize_history` structural repair and explicit `/compact` start a new epoch. Anthropic uses 2–3 stable `cache_control: ephemeral` breakpoints; OpenAI Responses binds session `prompt_cache_key`.
- **Derived-view compaction**: Approaching high-water context or invoking `/compact` folds early turns while preserving full transcripts in out-of-repo JSONL. **Compacted summaries are derived views only and may never be cited as clinical ledger truth**; facts must be re-read from `main`, the working branch, or original read-only sources.
- **Bounded tool outputs & surgical edits**: Read-only tools never silently truncate oversized content; they return bounded slices with explicit totals and pagination guidance. Note updates provide `ledger_edit` (`old_string` must match uniquely) to prevent long clinical histories from being lost during whole-file rewrites.

---

## 3. Current Shape & Explicit Non-Goals

### Current Runtime Shape (development rebaseline — Reference Clinical Distribution #0 on `LuoYin v0.1.2`)
- **Pure-Rust UI-agnostic clinical distribution single binary**: Embeds the upstream pure-Rust [`LuoYin v0.1.2`](https://github.com/wangjirong670/LuoYin) kernel (`luoyin-ledger` ⊂ `luoyin-runtime` ⊂ `luoyin-daemon`) at compile time and adds only the clinical assembly layer (`CLINICIAN.md` + `enable_plugin_author = true` + read-only five-group `GET /api/doctor`), Kernel Slot 1 (`clinical_dose_unit` and `clinical_formulas` cross-specialty deterministic verifiers with live `source_sha256`), Kernel Slot 2 (`ClinicalGatePolicy` restrict-only audit gate for `X-Clinical-Encounter` & correction rationale), the distribution's own restrict-only `ClinicalToolPolicy` for tool admission, and the lightweight clinician Reference CLI (`src/cli/*`: inline REPL with `/timeline`, `/copy`, `/export`, `/attach`, `Ctrl+V`/`Alt+V` clipboard PNG capture, `@` four-namespace completion, `/clinician`, `/doctor`, `/<skill>`; headless `-p`; and 0-LLM deterministic subcommands).
- **Mechanism vs. policy boundary**: Domain-neutral ledger, verification, agent-loop, provider-profile, read-only `subagent`, and MCP observation bus mechanics are maintained upstream in `LuoYin`; the final clinician-facing frontend form (CLI / Clinical-OS Studio / third-party client) remains cleanly decoupled over open HTTP/SSE JSON APIs (`/api/ledgers/*`, `/api/chat`, `/api/provider/*`, `/api/operator`, `/api/doctor`).
- **Upstream LLM protocols + offline mock**: `openai-chat`, `openai-responses`, and `anthropic-messages` (including `LuoYin v0.1.1` trailing TCP reset tolerance for local HTTP/1.0 servers), plus a deterministic offline `mock` test provider.

### Explicit Non-Goals (Guardrails Against Paradigm Drift)
The following features from general-purpose coding agents or legacy platforms conflict with clinical authority boundaries or bloat the kernel and are **excluded from the Clinical-OS core**:
1. **Automatic cross-session memory distillation**: Silently creates an unverified shadow clinical memory bypassing `main` and deterministic verification. Durable clinical truth lives solely in immutable `main`, in-place read-only sources, and out-of-repo read-only transcripts.
2. **Shell command approval sandboxes / execpolicy**: Clinical-OS enforces authority via branch isolation and `MainGate` rather than layering a shell-execution approval engine.
3. **Heavyweight event-hook engines**: Specialty extension relies strictly on standard Plugins (`SKILL.md` + `sources/` + `.mcp.json`).
4. **App-store metadata, telemetry, cloud-hosted session sync, or biometric/PKI signatures**: Outside the local-first, single-binary research scope and Confirm · Record boundary.
5. **Keyword-based Skill auto-routing**: Skill discovery and invocation belong to the model reading the short summary index — never static keyword triggers.
6. **Separate Checkpoint/Rewind, TodoWrite, or Plan Mode subsystems**: Working-branch Git commits and out-of-repo transcript recovery already cover iteration cleanly without duplicate abstractions.
