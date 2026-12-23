use luoyin_ledger::{
    CheckKind, CheckResult, CheckStatus, CustomCheckHandler, LiveSourceSha256, SourceRoot,
};
use serde::Deserialize;
use serde_json::Value;

/// Registered name for Clinical-OS Kernel Slot 1 (`CheckSpec::Custom { name: "clinical_formulas", .. }`).
pub const CLINICAL_FORMULAS_EVALUATOR_NAME: &str = "clinical_formulas";

/// Standard serum creatinine conversion factor (`1 mg/dL = 88.4 umol/L`).
const SCR_UMOL_PER_MG_DL: f64 = 88.4;

/// Policy-fixed maximum absolute tolerances. A claim may only tighten these.
const BMI_POLICY_TOL: f64 = 0.05;
const BSA_POLICY_TOL: f64 = 0.01;
const CRCL_POLICY_TOL: f64 = 0.5;
const EGFR_POLICY_TOL: f64 = 0.5;

#[derive(Debug, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum FormulaPayload {
    /// Body Mass Index: `weight_kg / (height_cm / 100)^2` (kg/m^2).
    Bmi {
        weight_kg: f64,
        height_cm: f64,
        expected_bmi: f64,
        #[serde(default)]
        tolerance: Option<f64>,
    },
    /// Mosteller Body Surface Area: `sqrt((height_cm * weight_kg) / 3600)` (m^2).
    BsaMosteller {
        weight_kg: f64,
        height_cm: f64,
        expected_bsa: f64,
        #[serde(default)]
        tolerance: Option<f64>,
    },
    /// Cockcroft-Gault Creatinine Clearance (mL/min):
    /// `((140 - age_years) * weight_kg) / (72 * scr_mg_dl) * (0.85 if female else 1.0)`.
    CrclCockcroftGault {
        age_years: f64,
        weight_kg: f64,
        scr_value: f64,
        scr_unit: String,
        sex: String,
        expected_crcl: f64,
        #[serde(default)]
        tolerance: Option<f64>,
    },
    /// Race-Free CKD-EPI 2021 Creatinine eGFR (mL/min/1.73m^2):
    /// `142 * min(SCr/k, 1)^a * max(SCr/k, 1)^(-1.200) * 0.9938^age * (1.012 if female else 1.0)`.
    #[serde(rename = "egfr_ckd_epi_2021", alias = "egfr_ckd_epi2021")]
    EgfrCkdEpi2021 {
        age_years: f64,
        scr_value: f64,
        scr_unit: String,
        sex: String,
        expected_egfr: f64,
        #[serde(default)]
        tolerance: Option<f64>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BiologicalSex {
    Male,
    Female,
}

fn parse_sex(raw: &str) -> Option<BiologicalSex> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "male" | "m" | "男" => Some(BiologicalSex::Male),
        "female" | "f" | "女" => Some(BiologicalSex::Female),
        _ => None,
    }
}

fn scr_to_mg_dl(value: f64, unit: &str) -> Option<f64> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    match unit.trim().to_ascii_lowercase().as_str() {
        "mg/dl" => Some(value),
        "umol/l" | "μmol/l" | "µmol/l" => Some(value / SCR_UMOL_PER_MG_DL),
        _ => None,
    }
}

fn is_valid_positive(v: f64) -> bool {
    v.is_finite() && v > 0.0
}

fn resolve_tolerance(explicit: Option<f64>, policy_max_abs: f64) -> Result<f64, String> {
    match explicit {
        None => Ok(policy_max_abs),
        Some(t) if !t.is_finite() || t < 0.0 => {
            Err(format!("tolerance 必须为非负有限数值，收到 {t}"))
        }
        Some(t) if t > policy_max_abs => Err(format!(
            "tolerance 超出评估器策略上限（声明 ±{t} > 策略上限 ±{policy_max_abs}），禁止放宽确定性门禁"
        )),
        Some(t) => Ok(t),
    }
}

fn eval_tolerance_or_fail(
    id: &str,
    source_rel_path: Option<&str>,
    explicit: Option<f64>,
    policy_max_abs: f64,
) -> Result<f64, Box<CheckResult>> {
    match resolve_tolerance(explicit, policy_max_abs) {
        Ok(tolerance) => Ok(tolerance),
        Err(message) => {
            let status = if explicit.is_some_and(|t| t.is_finite() && t > policy_max_abs) {
                CheckStatus::Fail
            } else {
                CheckStatus::Unverified
            };
            Err(Box::new(build_result(id, status, source_rel_path, message)))
        }
    }
}

fn build_result(
    spec_id: &str,
    status: CheckStatus,
    source_rel_path: Option<&str>,
    detail: String,
) -> CheckResult {
    CheckResult {
        spec_id: spec_id.to_string(),
        kind: CheckKind::Custom,
        status,
        source_rel_path: source_rel_path.map(ToOwned::to_owned),
        source_sha256: None,
        detail,
        context_excerpt: None,
    }
}

/// Kernel Slot 1 (`CustomCheckHandler`):
/// Pure synchronous, deterministic cross-specialty clinical mathematical formula verifier
/// (`bmi`, `bsa_mosteller`, `crcl_cockcroft_gault`, `egfr_ckd_epi_2021`).
///
/// Strictly verifies objective arithmetic without clinical diagnosis or decision trees; never fails open.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClinicalFormulasEvaluator;

impl CustomCheckHandler for ClinicalFormulasEvaluator {
    fn evaluate_custom(
        &self,
        id: &str,
        _name: &str,
        source_rel_path: Option<&str>,
        payload: &Value,
        source_root: Option<&SourceRoot>,
    ) -> CheckResult {
        let parsed: FormulaPayload = match serde_json::from_value(payload.clone()) {
            Ok(p) => p,
            Err(err) => {
                return build_result(
                    id,
                    CheckStatus::Unverified,
                    source_rel_path,
                    format!("clinical_formulas 参数不完整或格式无效: {err}"),
                );
            }
        };

        let mut res = match parsed {
            FormulaPayload::Bmi {
                weight_kg,
                height_cm,
                expected_bmi,
                tolerance,
            } => eval_bmi(
                id,
                source_rel_path,
                weight_kg,
                height_cm,
                expected_bmi,
                tolerance,
            ),
            FormulaPayload::BsaMosteller {
                weight_kg,
                height_cm,
                expected_bsa,
                tolerance,
            } => eval_bsa_mosteller(
                id,
                source_rel_path,
                weight_kg,
                height_cm,
                expected_bsa,
                tolerance,
            ),
            FormulaPayload::CrclCockcroftGault {
                age_years,
                weight_kg,
                scr_value,
                scr_unit,
                sex,
                expected_crcl,
                tolerance,
            } => eval_crcl_cg(
                id,
                source_rel_path,
                age_years,
                weight_kg,
                scr_value,
                &scr_unit,
                &sex,
                expected_crcl,
                tolerance,
            ),
            FormulaPayload::EgfrCkdEpi2021 {
                age_years,
                scr_value,
                scr_unit,
                sex,
                expected_egfr,
                tolerance,
            } => eval_egfr_ckd_epi_2021(
                id,
                source_rel_path,
                age_years,
                scr_value,
                &scr_unit,
                &sex,
                expected_egfr,
                tolerance,
            ),
        };

        if let Some(rel) = source_rel_path.map(str::trim).filter(|s| !s.is_empty()) {
            match source_root {
                Some(root) => match root.live_sha256(rel) {
                    Ok(sha) => {
                        res.source_sha256 = Some(sha);
                    }
                    Err(err) => {
                        if res.status == CheckStatus::Pass {
                            res.status = CheckStatus::Unverified;
                        }
                        res.detail = format!("{} [关联真源 '{}' 不可读: {err}]", res.detail, rel);
                    }
                },
                None => {
                    if res.status == CheckStatus::Pass {
                        res.status = CheckStatus::Unverified;
                    }
                    res.detail = format!(
                        "{} [未配置只读真源目录，无法锚定 '{}' 的 SHA-256]",
                        res.detail, rel
                    );
                }
            }
        }

        res
    }
}

fn compare_formula(
    id: &str,
    source_rel_path: Option<&str>,
    label: &str,
    unit: &str,
    computed: f64,
    expected: f64,
    tol: f64,
) -> CheckResult {
    let diff = (computed - expected).abs();
    let scale = computed.abs().max(expected.abs());
    let rounding_slack = (scale * f64::EPSILON * 8.0).max(1e-12);
    if diff <= tol + rounding_slack {
        build_result(
            id,
            CheckStatus::Pass,
            source_rel_path,
            format!("{label} = {computed:.2} {unit} (claimed {expected:.2} {unit}, tol ±{tol})"),
        )
    } else {
        build_result(
            id,
            CheckStatus::Fail,
            source_rel_path,
            format!(
                "{label} 算术不匹配: 实算 {computed:.2} {unit}，但声明为 {expected:.2} {unit}（误差 {diff:.2} > ±{tol}）"
            ),
        )
    }
}

fn eval_bmi(
    id: &str,
    source_rel_path: Option<&str>,
    weight_kg: f64,
    height_cm: f64,
    expected_bmi: f64,
    tolerance: Option<f64>,
) -> CheckResult {
    if !is_valid_positive(weight_kg)
        || !is_valid_positive(height_cm)
        || !is_valid_positive(expected_bmi)
    {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            "bmi 需要正有限数值 weight_kg、height_cm 与 expected_bmi".to_string(),
        );
    }
    let tol = match eval_tolerance_or_fail(id, source_rel_path, tolerance, BMI_POLICY_TOL) {
        Ok(t) => t,
        Err(res) => return *res,
    };
    let h_m = height_cm / 100.0;
    let computed = weight_kg / (h_m * h_m);
    compare_formula(
        id,
        source_rel_path,
        "BMI",
        "kg/m^2",
        computed,
        expected_bmi,
        tol,
    )
}

fn eval_bsa_mosteller(
    id: &str,
    source_rel_path: Option<&str>,
    weight_kg: f64,
    height_cm: f64,
    expected_bsa: f64,
    tolerance: Option<f64>,
) -> CheckResult {
    if !is_valid_positive(weight_kg)
        || !is_valid_positive(height_cm)
        || !is_valid_positive(expected_bsa)
    {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            "bsa_mosteller 需要正有限数值 weight_kg、height_cm 与 expected_bsa".to_string(),
        );
    }
    let tol = match eval_tolerance_or_fail(id, source_rel_path, tolerance, BSA_POLICY_TOL) {
        Ok(t) => t,
        Err(res) => return *res,
    };
    let computed = ((height_cm * weight_kg) / 3600.0).sqrt();
    compare_formula(
        id,
        source_rel_path,
        "BSA (Mosteller)",
        "m^2",
        computed,
        expected_bsa,
        tol,
    )
}

#[allow(clippy::too_many_arguments)]
fn eval_crcl_cg(
    id: &str,
    source_rel_path: Option<&str>,
    age_years: f64,
    weight_kg: f64,
    scr_value: f64,
    scr_unit: &str,
    sex_raw: &str,
    expected_crcl: f64,
    tolerance: Option<f64>,
) -> CheckResult {
    if !is_valid_positive(age_years)
        || age_years >= 140.0
        || !is_valid_positive(weight_kg)
        || !is_valid_positive(expected_crcl)
    {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            "crcl_cockcroft_gault 需要有效正值 age_years (<140)、weight_kg 与 expected_crcl"
                .to_string(),
        );
    }
    let Some(sex) = parse_sex(sex_raw) else {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            format!("无法识别 sex '{sex_raw}'（允许: male | female）"),
        );
    };
    let Some(scr_mg_dl) = scr_to_mg_dl(scr_value, scr_unit) else {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            format!("无效肌酐值或单位 '{scr_value} {scr_unit}'（允许单位: mg/dL | umol/L）"),
        );
    };
    let tol = match eval_tolerance_or_fail(id, source_rel_path, tolerance, CRCL_POLICY_TOL) {
        Ok(t) => t,
        Err(res) => return *res,
    };

    let sex_factor = match sex {
        BiologicalSex::Male => 1.0,
        BiologicalSex::Female => 0.85,
    };
    let computed = ((140.0 - age_years) * weight_kg) / (72.0 * scr_mg_dl) * sex_factor;
    compare_formula(
        id,
        source_rel_path,
        "CrCl (Cockcroft-Gault)",
        "mL/min",
        computed,
        expected_crcl,
        tol,
    )
}

#[allow(clippy::too_many_arguments)]
fn eval_egfr_ckd_epi_2021(
    id: &str,
    source_rel_path: Option<&str>,
    age_years: f64,
    scr_value: f64,
    scr_unit: &str,
    sex_raw: &str,
    expected_egfr: f64,
    tolerance: Option<f64>,
) -> CheckResult {
    if !is_valid_positive(age_years) || age_years < 18.0 || !is_valid_positive(expected_egfr) {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            "egfr_ckd_epi_2021 需要正有限数值 expected_egfr 且 age_years >= 18（成人公式）"
                .to_string(),
        );
    }
    let Some(sex) = parse_sex(sex_raw) else {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            format!("无法识别 sex '{sex_raw}'（允许: male | female）"),
        );
    };
    let Some(scr_mg_dl) = scr_to_mg_dl(scr_value, scr_unit) else {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            format!("无效肌酐值或单位 '{scr_value} {scr_unit}'（允许单位: mg/dL | umol/L）"),
        );
    };
    let tol = match eval_tolerance_or_fail(id, source_rel_path, tolerance, EGFR_POLICY_TOL) {
        Ok(t) => t,
        Err(res) => return *res,
    };

    let (kappa, alpha, sex_factor) = match sex {
        BiologicalSex::Female => (0.7, -0.241, 1.012),
        BiologicalSex::Male => (0.9, -0.302, 1.0),
    };
    let ratio = scr_mg_dl / kappa;
    let computed = 142.0
        * ratio.min(1.0).powf(alpha)
        * ratio.max(1.0).powf(-1.200)
        * 0.9938_f64.powf(age_years)
        * sex_factor;
    compare_formula(
        id,
        source_rel_path,
        "eGFR (CKD-EPI 2021)",
        "mL/min/1.73m^2",
        computed,
        expected_egfr,
        tol,
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn eval(payload: Value) -> CheckResult {
        ClinicalFormulasEvaluator.evaluate_custom(
            "f-1",
            CLINICAL_FORMULAS_EVALUATOR_NAME,
            None,
            &payload,
            None,
        )
    }

    #[test]
    fn bmi_and_bsa_mosteller_pass_and_fail() {
        let bmi_ok = eval(json!({
            "mode": "bmi",
            "weight_kg": 70.0,
            "height_cm": 175.0,
            "expected_bmi": 22.86
        }));
        assert_eq!(bmi_ok.status, CheckStatus::Pass, "{}", bmi_ok.detail);

        let bmi_bad = eval(json!({
            "mode": "bmi",
            "weight_kg": 70.0,
            "height_cm": 175.0,
            "expected_bmi": 26.0
        }));
        assert_eq!(bmi_bad.status, CheckStatus::Fail);

        let bsa_ok = eval(json!({
            "mode": "bsa_mosteller",
            "weight_kg": 70.0,
            "height_cm": 175.0,
            "expected_bsa": 1.84
        }));
        assert_eq!(bsa_ok.status, CheckStatus::Pass, "{}", bsa_ok.detail);
    }

    #[test]
    fn crcl_cockcroft_gault_supports_mg_dl_and_umol_l_and_sex_factor() {
        // Male 60y, 72 kg, SCr 1.0 mg/dL => ((140-60)*72)/(72*1.0) = 80.0 mL/min
        let male_ok = eval(json!({
            "mode": "crcl_cockcroft_gault",
            "age_years": 60,
            "weight_kg": 72,
            "scr_value": 1.0,
            "scr_unit": "mg/dL",
            "sex": "male",
            "expected_crcl": 80.0
        }));
        assert_eq!(male_ok.status, CheckStatus::Pass, "{}", male_ok.detail);

        // Female 60y, 72 kg, SCr 88.4 umol/L (1.0 mg/dL) => 80.0 * 0.85 = 68.0 mL/min
        let female_ok = eval(json!({
            "mode": "crcl_cockcroft_gault",
            "age_years": 60,
            "weight_kg": 72,
            "scr_value": 88.4,
            "scr_unit": "μmol/L",
            "sex": "female",
            "expected_crcl": 68.0
        }));
        assert_eq!(female_ok.status, CheckStatus::Pass, "{}", female_ok.detail);

        // Wrong sex factor (forgetting 0.85) hard-fails.
        let female_wrong = eval(json!({
            "mode": "crcl_cockcroft_gault",
            "age_years": 60,
            "weight_kg": 72,
            "scr_value": 88.4,
            "scr_unit": "umol/L",
            "sex": "female",
            "expected_crcl": 80.0
        }));
        assert_eq!(female_wrong.status, CheckStatus::Fail);
    }

    #[test]
    fn egfr_ckd_epi_2021_matches_reference_values() {
        // Female 50y, SCr 1.0 mg/dL => 142 * 1 * (1/0.7)^(-1.2) * 0.9938^50 * 1.012 ≈ 68.78
        let f_ok = eval(json!({
            "mode": "egfr_ckd_epi_2021",
            "age_years": 50,
            "scr_value": 1.0,
            "scr_unit": "mg/dL",
            "sex": "female",
            "expected_egfr": 68.8
        }));
        assert_eq!(f_ok.status, CheckStatus::Pass, "{}", f_ok.detail);

        // Male 60y, SCr 88.4 umol/L (1.0 mg/dL) => 142 * 1 * (1/0.9)^(-1.2) * 0.9938^60 ≈ 86.09
        let m_ok = eval(json!({
            "mode": "egfr_ckd_epi_2021",
            "age_years": 60,
            "scr_value": 88.4,
            "scr_unit": "umol/L",
            "sex": "male",
            "expected_egfr": 86.1
        }));
        assert_eq!(m_ok.status, CheckStatus::Pass, "{}", m_ok.detail);
    }

    #[test]
    fn invalid_inputs_never_fail_open() {
        let bad_unit = eval(json!({
            "mode": "egfr_ckd_epi_2021",
            "age_years": 50,
            "scr_value": 1.0,
            "scr_unit": "mmol/L",
            "sex": "male",
            "expected_egfr": 90.0
        }));
        assert_eq!(bad_unit.status, CheckStatus::Unverified);

        let bad_sex = eval(json!({
            "mode": "crcl_cockcroft_gault",
            "age_years": 50,
            "weight_kg": 70,
            "scr_value": 1.0,
            "scr_unit": "mg/dL",
            "sex": "unknown",
            "expected_crcl": 80.0
        }));
        assert_eq!(bad_sex.status, CheckStatus::Unverified);
    }

    #[test]
    fn excessive_tolerance_and_minor_age_are_blocked() {
        let bad_bmi = eval(json!({
            "mode": "bmi",
            "weight_kg": 70.0,
            "height_cm": 175.0,
            "expected_bmi": 100.0,
            "tolerance": 100.0
        }));
        assert_eq!(bad_bmi.status, CheckStatus::Fail);

        let minor_egfr = eval(json!({
            "mode": "egfr_ckd_epi_2021",
            "age_years": 10,
            "scr_value": 1.0,
            "scr_unit": "mg/dL",
            "sex": "male",
            "expected_egfr": 117.59
        }));
        assert_eq!(minor_egfr.status, CheckStatus::Unverified);
    }
}
