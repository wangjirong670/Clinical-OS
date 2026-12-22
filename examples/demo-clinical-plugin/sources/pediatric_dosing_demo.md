# Synthetic Dosing Reference Card (Zero-Copyright Teaching Fixture)

> **DISCLAIMER**: This document contains **fictional, zero-copyright synthetic reference values** created exclusively for testing deterministic quote verification (`verify_quote`) and mathematical verification (`clinical_dose_unit` / `clinical_formulas`) in Clinical-OS. Do **NOT** use these numbers for real clinical prescribing.

## Section 1 · Demo Analgesic-X (Oral Suspension)
- Standard demonstration weight-based schedule: `10 mg/kg/dose`, administered `3 doses/day` (`30 mg/kg/day`).
- Demonstration single-dose ceiling: `500 mg` per single administration.
- Demonstration oral suspension concentration: `100 mg` per `5 mL` (`20 mg/mL`).
- Example synthetic check target for a `20 kg` teaching case:
  - Single dose: `200 mg` (`20 kg × 10 mg/kg = 200 mg`, equivalent to `200000 mcg`).
  - Daily total: `600 mg/day` (`200 mg × 3 doses/day = 600 mg`).

## Section 2 · Demo Renal Function Screening Thresholds
- Synthetic teaching reminder: always verify deterministic `BMI`, `BSA (Mosteller)`, `CrCl (Cockcroft-Gault)`, and `eGFR (CKD-EPI 2021)` calculations independently before adjusting renally cleared demonstration regimens.
- Follow-up washout window for demonstration protocol: `14` calendar days after baseline assessment.
