---
name: weight-dose-audit
description: Synthetic teaching workflow for grounding weight-based dosing notes against bundled read-only reference cards and deterministic unit/dose checks.
---

# Weight-Based Dosing & Citation Audit (Synthetic Demo Skill)

> **Teaching Fixture Notice**: All reference figures in this plugin are **synthetic, zero-copyright demonstration values** intended solely to test Clinical-OS verification workflows (not for real patient care).

## Scope
Use this skill when practicing an end-to-end **read source -> draft note -> verify quote + deterministic math -> human confirm-and-record** cycle with the bundled `plugin:demo-clinical-protocol/pediatric_dosing_demo.md` reference card.

## Reference Checklist
1. Read `plugin:demo-clinical-protocol/pediatric_dosing_demo.md` before drafting any dosing figures.
2. Anchor verbatim excerpts from the reference card using `verify_quote` claims.
3. Anchor weight-based single/daily dose arithmetic and `mg <-> mcg` / `mL <-> L` conversions using `custom` (`clinical_dose_unit`) claims with `source_rel_path: "plugin:demo-clinical-protocol/pediatric_dosing_demo.md"`.
4. Leave final clinical sign-off to the human operator via **Confirm · Record** (`MainGate`).
