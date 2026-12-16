# Synthetic Clinical Reference Demo (Non-Clinical Test Fixture)

> **Notice**: This file is a **synthetic demonstration fixture** created solely to test Clinical-OS's read-only source engine (`search_source`, `read_source`, `verify_quote`) and TOCTOU `sha256` change detection. It is **NOT** real medical advice.

## Section 1. Antiplatelet Washout Window (Synthetic Rule)

1.1 **Clopidogrel**: Prior to elective neuraxial block, paravertebral nerve block, or percutaneous needle-knife release, discontinue clopidogrel continuously for at least **7 full calendar days** (counted from the day after the last dose). Procedures performed before completing 7 full days of washout are contraindicated.

1.2 **Aspirin (100 mg qd)**: Peripheral myofascial trigger-point release does not require discontinuation. For neuraxial or epidural procedures, hold for 5 days and verify platelet count >= 90 x 10^9/L and INR <= 1.3.

## Section 2. Renal Threshold for Postoperative NSAIDs (Synthetic Rule v1)

2.1 When estimated creatinine clearance (**CrCl**) is **< 45 mL/min**, systemic NSAIDs (including diclofenac sodium and ibuprofen) are strictly contraindicated.

2.2 When CrCl is between **45 and 60 mL/min** without gastrointestinal bleeding history, short-term half-dose administration may be considered with serum creatinine rechecked every 48 hours.

2.3 Patients with a documented history of peptic ulcer perforation or gastrointestinal bleeding have a lifelong contraindication to oral and intravenous NSAIDs.
