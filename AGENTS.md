# Clinical-OS · AGENTS.md (First Principles & Architectural Charter)

[简体中文](AGENTS.zh-CN.md) · [README](README.md) · [Invariants (`INVARIANTS.md`)](INVARIANTS.md)

> **Scope**: This document defines the highest-level axioms and paradigm boundaries of `Clinical-OS` — **Reference Clinical Distribution #0** built on the upstream universal kernel [`LuoYin`](https://github.com/wangjirong670/LuoYin) — sitting above [`INVARIANTS.md`](INVARIANTS.md). Any legacy-paradigm habit, boundary violation, or bolt-on patch conflicting with this charter is rejected outright.

---

## 1. Three First Principles

1. **Intelligence as a Utility (Supply Curve)**: Reasoning intelligence is a metered utility whose capability rises monotonically while marginal cost falls monotonically. Ride this slope with dynamic compute instead of static rules, and refuse to write "ceiling code" (keyword routers, intent classifiers, hardcoded symptom trees, 3-stage waterfalls) that rots with every foundation-model generation.
2. **Human-AI Bandwidth Inversion (Division of Labor)**: Return high-dimensional cognition, clinical synthesis, and tool orchestration to the AI runtime; **provide only orthogonal primitive tools and type-level authority boundaries**, never babysitting workflow instructions in System Prompts or tool `description`s. Humans focus on **physical sensing** (clinical encounter/exam), **operational execution**, and **accountability** (confirming clinical truth).
3. **Native Reconstruction of Production Relations (Paradigm Boundary)**: Discard legacy HIS/EMR form locks, closed formats, and incremental patches; rebuild natively around an **ultra-thin runtime + open upstream standards + deterministic objective verification loop** (deterministic fact checking and arithmetic only — never pretending to audit medical reasoning).

> **Core Thesis**: Treat cheap, compounding AI reasoning as the primary cognitive engine, strip away static controls designed for human limitations, and reconstruct the runtime and data foundation natively.

### Paradigm Anchor (Guarding Against Legacy Drift)
- For agent loops, tool primitives, configuration/sessions, plugin extensibility, and core/client separation, align with modern AI-native agent runtimes and open upstream protocols (minimal orthogonal primitives, pure-Rust core engine, decoupled API backend, standard plugins and MCP conventions) — never slide back into traditional HIS/EMR static forms or waterfall pipelines.
- Deliberate divergence is permitted **only** for the three clinical invariants and explicit non-goals in [`INVARIANTS.md`](INVARIANTS.md).

---

## 2. Five Systems Engineering Iron Laws (Distro Boundary)

The ecosystem evolves strictly in one direction: `Clinical-OS Studio (UI)` → **`Clinical-OS (Distro)`** → `LuoYin (Kernel)`. As the middle distribution layer, this repository enforces five iron laws:

1. **Mechanism in Kernel, Policy in Distro**: Universal ledger mechanics, three-light engine, agent loop, LLM protocols, MCP observation bus, and read-only subagents live in upstream `LuoYin` as the single source of truth — **never copy kernel code back downstream**. This repo owns strictly the thin clinical assembly layer, dual kernel slots (Slot 1: `clinical_dose_unit` / `clinical_formulas`; Slot 2: `ClinicalGatePolicy`), admission policy (`ClinicalToolPolicy`), clinical diagnostics (`/api/doctor`), and the clinician Reference CLI (`src/cli/`).
2. **Userspace-First (Absorb, Never Leak Upstream)**: Additional routes serving clinical workflows or frontend control panels mount outside `luoyin-daemon`'s `build_router()` — **never bloat `LuoYin` kernel for CLI/GUI convenience**.
3. **One-Way Dependency & Monotonic Restriction**: Distribution slots may **only tighten authority or verification gates** (e.g., `ClinicalToolPolicy` restricting MCP exposure to explicitly read-only tools; `ClinicalGatePolicy` requiring objective rationale on red-ink corrections) — never weaken or bypass kernel invariants.
4. **Push Down First, Promote Later (Rule of Three)**: When unsure whether a capability belongs in the kernel, prove it here in the distribution first; propose promoting it into `LuoYin` only when proven domain-agnostic across multiple frontends/domains and impossible to keep safe or atomic outside the kernel.
5. **Immutable Public Tags & Verify Before Tagging**: Never overwrite or delete published remote tags; fix mistakes by releasing forward. Cross-repo changes must be verified on feature branches using local `[patch]`/`path` overrides before releasing strictly in order: `LuoYin tag → Clinical-OS bump → Studio align`.

---

## 3. Non-Negotiable Engineering Red Lines

> Full normative terms live in [`INVARIANTS.md`](INVARIANTS.md); core red lines are summarized below:

1. **Invariant 1 · Models Never Write Clinical Truth**: Authority follows Git branches — models are prevented at the Rust type-system level from writing `refs/heads/main` (`BranchHandle` vs `MainGate`). Working branches are 100% open with zero private syntax or form locks. The sole irreversible action is a human-confirmed dual-parent `MainGate` merge into `main`.
2. **Invariant 2 · Deterministic Three-Light Verification Gate**: Only deterministic code judges `PASS / UNVERIFIED / FAIL` (never regex/keyword heuristics over free text; never aggressive punctuation or full/half-width normalization). 🔴 `FAIL` hard-blocks (`HTTP 422`); 🟡 `UNVERIFIED` never fails open (missing/stale/modified sources require explicit human acknowledgement; pure clinical notes with 0 checks honestly record `UNVERIFIED` without checkbox fatigue); 🟢 `PASS` passes with automatic surrounding context. Reports attach via `gix` notes (`refs/notes/verify`, anchored on `<merge_commit>^2`) with zero file-tree pollution.
3. **Invariant 3 · Confirm · Record & Accounting Trichotomy**: During this open-source research stage, **never claim "legal electronic signature" or "clinical sign-off"**; use **Confirm · Record** uniformly. Dual-parent posting follows `LuoYin`'s frozen accounting trichotomy (`Posting-Kind: entry` / `estimate-change` / `correction` red-ink reversal permanently preserving history, with objective rationale enforced by `ClinicalGatePolicy`), passes validated `X-Clinical-Encounter` trailers, and separates `Occurred-At` from `Confirmed-At`.
4. **Storage, Plugins, Observation Isolation & Cache**: Driven by pure-Rust zero-network `gix`; full traces live in out-of-repo append-only `jsonl`; specialty skills, read-only ground truth, and external tools live in standard Plugins (`.claude-plugin/plugin.json` + `skills/` + `sources/` + `.mcp.json`) with write protection on `sources/` and `.mcp.json`, observation-only multimodal/MCP outputs (never granting 🟢 `PASS`), and `ToolAccess::ReadOnly` isolation for `subagent`. Enforce Prompt Cache static-prefix discipline, derived-view `/compact` folding, and **never synthesize uncontrolled cross-session clinical memory bypassing `main`**.
5. **Runtime Shape & Security Boundaries**: Pure-Rust headless core + pure HTTP/SSE JSON API daemon (`serve --port 0`) + lightweight Reference CLI (no coupled frontend build chain). Standardize on three LLM protocols (`openai-chat`, `openai-responses`, `anthropic-messages`) plus offline `mock`. Never score evaluations with keyword/regex matchers. Never commit `.env`, plaintext secrets, copyrighted textbook dumps, or real patient PHI/PII.
6. **Build Tools Not Behavioral Rules & Anti-Overengineering Brake**:
   - Enforce authority and safety strictly through types and deterministic code; specialty methodology and personal preferences belong strictly in optional external layers (Plugin `SKILL.md` and human-authored `CLINICIAN.md`), never hardcoded into the kernel.
   - Stay lean: do not pile up speculative defensive layers for hypothetical adversarial threat models; fix real observed defects and invariant violations only.

---

## 4. Reading Order

1. **[`README.md`](README.md)** / **[`README.zh-CN.md`](README.zh-CN.md)** — Positioning, architecture overview, and quick start.
2. **`AGENTS.md` (this file)** / **[`AGENTS.zh-CN.md`](AGENTS.zh-CN.md)** — First principles, five iron laws, and engineering red lines.
3. **[`INVARIANTS.md`](INVARIANTS.md)** / **[`INVARIANTS.zh-CN.md`](INVARIANTS.zh-CN.md)** — Normative specification of the three invariants, storage/plugin/cache foundation, and explicit non-goals.
4. **[`CONTRIBUTING.md`](CONTRIBUTING.md)** — Contribution standards and AGPL-3.0 / commercial dual-licensing terms.
