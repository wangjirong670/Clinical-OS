# Demo Clinical Plugin (`demo-clinical-protocol`)

A **zero-copyright, synthetic teaching plugin** conforming to the standard `.claude-plugin` layout so anyone can try the complete Clinical-OS verification loop in 60 seconds:

1. **Import in Clinical-OS Studio**: Open **Plugins & Skills** -> **Import Local Plugin** -> select this `examples/demo-clinical-plugin` directory.
2. **Or mount via CLI**: Copy this folder into `<data_dir>/plugins/demo-clinical-protocol` and start `clinical-os`.
3. **Try the end-to-end loop**:
   - Invoke `/weight-dose-audit` (or ask the model to draft a synthetic `20 kg` Demo Analgesic-X note grounded in `plugin:demo-clinical-protocol/pediatric_dosing_demo.md`).
   - Open **Review** to inspect live SHA-256 `verify_quote` + `clinical_dose_unit` green-light verification, then seal onto `main` via **Confirm · Record**.
