# Clinical-OS · AGENTS.md (First Principles & Architectural Charter)

[简体中文](AGENTS.zh-CN.md) · [README](README.md) · [Invariants (`INVARIANTS.md`)](INVARIANTS.md)

> **Scope**: This document defines the highest-level axioms and paradigm boundaries of Clinical-OS, sitting above [`INVARIANTS.md`](INVARIANTS.md). Every developer and AI agent collaborating on design, review, or implementation must evaluate proposals against the three principles below. Legacy-paradigm habits or bolt-on patches that violate this charter are rejected outright.

---

## 1. Three First Principles

### 1.1 Intelligence as a Utility (Supply Curve)
Reasoning intelligence has become a metered, standardized utility whose capability increases monotonically while marginal cost declines monotonically. Architecture must ride this slope: replace static human-authored heuristics with dynamic reasoning compute, and refuse to write "ceiling code" that depreciates with every foundation-model generation.

### 1.2 Human-AI Bandwidth Inversion (Division of Labor)
Humans are constrained by short working memory, fluctuating attention, low retrieval bandwidth, and biological sleep; on pure information processing and high-dimensional synthesis, frontier models systematically outperform humans. Architecture must stop "low-bandwidth throttling of high-bandwidth cognition": return core cognitive orchestration to the AI runtime, while humans focus on **physical sensing** (real clinical encounters and examinations), **operational execution** (real clinical actions), and **accountability** (reviewing and confirming clinical truth).

### 1.3 Native Reconstruction of Production Relations (Paradigm Boundary)
Workflow locks, foolproofing ceremonies, and rigid data shapes designed to accommodate human limitations inherently resist AI-native productivity. Stop bolting patches onto legacy software; rebuild from scratch around an ultra-thin runtime, open upstream standards, and deterministic objective verification.

**Core Thesis**: **Treat cheap, compounding AI reasoning as the primary cognitive engine, strip away static controls designed for human limitations, and reconstruct the runtime and data foundation natively.**

### Paradigm Anchor (Guarding Against Legacy Drift)
- For agent loops, tool primitives, configuration/sessions, plugin extensibility, and core/client separation, align with modern AI-native agent runtimes and open upstream protocols (minimal orthogonal primitives, pure-Rust core engine, decoupled API backend, standard plugins and MCP conventions) — never slide back into traditional HIS/EMR static forms or waterfall pipelines.
- Any deliberate divergence from general-purpose agent runtimes is permitted **only** for the three clinical invariants and the explicit non-goals defined in [`INVARIANTS.md`](INVARIANTS.md).

---

## 2. Architectural Review Yardstick

| Dimension | AI-Native Reconstruction (Do) | Legacy / Ceiling Code (Veto) |
|---|---|---|
| **Supply Curve (Principle 1)** | Ride the model capability slope: delegate complex reasoning, clinical correlation, and dynamic orchestration to the model so it improves automatically across generations | Keyword routers, intent classifiers, hardcoded symptom trees, 3-stage waterfalls, static clinical rules that rot with every model upgrade |
| **Division of Labor (Principle 2)** | Give the AI runtime an open, unshackled cognitive workspace; **provide only orthogonal primitive tools and type-level authority boundaries**, leaving tool selection and sequencing entirely to the model; keep humans focused on physical sensing, execution, and accountability | Constraining AI with human habits: forced draft templates, foolproof workflow locks, arbitrary step/format caps, or **babysitting sequence rules in System Prompts or tool `description`s** (e.g., "always call A before B") |
| **Paradigm Boundary (Principle 3)** | **Ultra-thin runtime** + **open upstream standards** (pure-Rust `gix`, standard LLM protocols, no closed black boxes) + **objective verification loop** (deterministic fact checking and arithmetic only — never pretending to audit medical reasoning) | Proprietary closed formats, incremental HIS/EMR bolt-on patches, regex/keyword matching masquerading as clinical verification |

---

## 3. Non-Negotiable Engineering Red Lines

Full normative terms live in [`INVARIANTS.md`](INVARIANTS.md); the core red lines are summarized here:

1. **Invariant 1 · Models Never Write Clinical Truth**: Authority follows Git branches — models are prevented at the Rust type-system level from writing `refs/heads/main` (`BranchHandle` vs `MainGate`). Working branches are 100% open with zero private syntax or form locks. The sole irreversible action in the system is a human-confirmed dual-parent `MainGate` merge into `main`.
2. **Invariant 2 · Deterministic Three-Light Verification Gate**: Only deterministic code judges `PASS / UNVERIFIED / FAIL` (never regex/keyword heuristics over free text; never aggressive punctuation or full/half-width normalization). **🔴 `FAIL` hard-blocks** (`HTTP 422`); **🟡 `UNVERIFIED` never fails open** (missing/modified/stale sources or incomplete evaluator parameters require explicit human acknowledgement; pure clinical notes with 0 checks honestly record `UNVERIFIED` without checkbox fatigue); **🟢 `PASS` passes** with automatic surrounding context. Reports attach via `gix` notes (`refs/notes/verify`, anchored on `<merge_commit>^2`) bound to Commit SHAs with zero file-tree pollution.
3. **Invariant 3 · Confirm · Record & Accounting Trichotomy**: During this open-source research stage, **never claim "legal electronic signature" or "clinical sign-off"**; use **Confirm · Record** uniformly. Dual-parent posting into `main` follows `LuoYin`'s frozen accounting trichotomy (`Posting-Kind: entry` / `estimate-change` / `correction` red-ink reversal preserving original history permanently, with mandatory objective rationale in commit `body` enforced by `ClinicalGatePolicy`), passes clinical encounter metadata via validated `X-Clinical-Encounter` trailers, and separates clinical occurrence time (`Occurred-At`) from posting confirmation time (`Confirmed-At`).
4. **Storage, Specialty Plugins, Subagent/MCP & Cache Discipline**: Cases are driven by pure-Rust `gix` (zero network features on `gix`, pure ODB + in-memory overlay dry-run). Full dialogue, reasoning traces, and raw tool trajectories live in out-of-repo append-only `jsonl` indexed by stable repo IDs (never polluting case trees). The kernel stays permanently specialty-agnostic; specialty skills, read-only ground truth, and external tools live in standard Plugins (`.claude-plugin/plugin.json` + `skills/` + `sources/` + `.mcp.json`; models are blocked at tool level from editing `sources/` or `.mcp.json`; multimodal images and external MCP outputs are observation-only and never grant 🟢 `PASS`; `subagent` is dually isolated to `ToolAccess::ReadOnly`). Enforce Prompt Cache static-prefix discipline, derived-view `/compact` folding, and **never synthesize uncontrolled cross-session clinical memory bypassing `main`**.
5. **Runtime Shape & Security Boundaries**: Pure-Rust headless core engine + pure HTTP/SSE JSON API daemon (`serve --port 0`) + lightweight Reference CLI (the final clinician-facing frontend — whether CLI, desktop GUI, or multi-client — remains intentionally unfixed and decoupled over open protocols; the core repository does not couple a frontend build chain). Upstream LLM access standardizes on three protocols (`openai-chat`, `openai-responses`, `anthropic-messages`) plus offline `mock`. Never score evaluations with keyword/regex matchers. Never commit `.env`, plaintext secrets, copyrighted textbook dumps, or real patient PHI/PII.
6. **Anti-Overengineering Brake (Keep It Thin)**: Stay lean. Do not pile up speculative defensive layers for hypothetical adversarial threat models; fix real observed defects and invariant violations only.
7. **Build Tools, Not Behavioral Rules (Anti-Soft-Control)**: Enforce authority and safety strictly through **types and deterministic code** (`BranchHandle` / `MainGate`, `ToolAccess::ReadOnly`, read-only `sources/` and `.mcp.json`), not verbal reminders. The kernel (code, System Prompt, tool `description`s) exposes orthogonal primitives and states parameter/return contracts and hard red lines objectively — never embedding workflow locks or step-by-step choreography. Specialty methodology and personal preferences belong strictly in optional external layers (Plugin `SKILL.md` and human-authored `CLINICIAN.md`).
8. **Distribution Architecture Boundary (`v1.0.0`+)**: Starting at `v1.0.0`, Clinical-OS is **Reference Clinical Distribution #0** built on the upstream universal kernel [**`LuoYin v0.1.2`**](https://github.com/wangjirong670/LuoYin) (the historical self-contained monolith is permanently frozen at tag `v0.7.0`). All domain-neutral ledger, verification, agent-loop, provider, MCP, and read-only subagent mechanics live in `LuoYin` as the single source of truth; this repository maintains strictly the thin clinical assembly layer, dual kernel slots (Slot 1: `clinical_dose_unit` and `clinical_formulas`; Slot 2: `ClinicalGatePolicy`) plus the distribution's own `ClinicalToolPolicy` admission policy, read-only `/api/doctor`, and clinician Reference CLI (`src/cli/`) — never copying kernel code back downstream.

## Reading Order
1. **[`README.md`](README.md)** / **[`README.zh-CN.md`](README.zh-CN.md)** — Positioning, architecture overview, exploratory evaluation, and quick start.
2. **`AGENTS.md` (this file)** / **[`AGENTS.zh-CN.md`](AGENTS.zh-CN.md)** — First principles, architectural review yardstick, and engineering red lines.
3. **[`INVARIANTS.md`](INVARIANTS.md)** / **[`INVARIANTS.zh-CN.md`](INVARIANTS.zh-CN.md)** — Normative specification of the three invariants, storage/plugin/cache foundation, and explicit non-goals.
4. **[`CONTRIBUTING.md`](CONTRIBUTING.md)** — Contribution standards and AGPL-3.0 / commercial dual-licensing terms.
