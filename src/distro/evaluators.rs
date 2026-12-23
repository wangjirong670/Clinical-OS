use luoyin_ledger::{
    CheckKind, CheckResult, CheckStatus, CustomCheckHandler, LiveSourceSha256, SourceRoot,
};
use serde::Deserialize;
use serde_json::Value;

/// Registered name for Clinical-OS Kernel Slot 1 (`CheckSpec::Custom { name: "clinical_dose_unit", .. }`).
pub const CLINICAL_DOSE_UNIT_EVALUATOR_NAME: &str = "clinical_dose_unit";

const DEFAULT_REL_TOLERANCE: f64 = 1e-6;
const DEFAULT_ABS_FLOOR: f64 = 1e-9;
/// Policy-fixed hard upper caps for claim-supplied tolerances (restrict-only).
const MAX_POLICY_REL_TOLERANCE: f64 = 1e-3;
const MAX_POLICY_ABS_FLOOR: f64 = 1e-6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dimension {
    Mass,
    Volume,
}

#[derive(Debug, Clone, Copy)]
struct UnitFactor {
    dimension: Dimension,
    /// Multiplier to convert a quantity in this unit to its canonical base unit (`ng` or `uL`).
    to_base: f64,
    canonical: &'static str,
}

fn parse_unit(raw: &str) -> Option<UnitFactor> {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        // Mass (base = ng)
        "ng" => Some(UnitFactor {
            dimension: Dimension::Mass,
            to_base: 1.0,
            canonical: "ng",
        }),
        "mcg" | "ug" | "μg" | "µg" => Some(UnitFactor {
            dimension: Dimension::Mass,
            to_base: 1e3,
            canonical: "mcg",
        }),
        "mg" => Some(UnitFactor {
            dimension: Dimension::Mass,
            to_base: 1e6,
            canonical: "mg",
        }),
        "g" => Some(UnitFactor {
            dimension: Dimension::Mass,
            to_base: 1e9,
            canonical: "g",
        }),
        "kg" => Some(UnitFactor {
            dimension: Dimension::Mass,
            to_base: 1e12,
            canonical: "kg",
        }),
        // Volume (base = uL)
        "ul" | "μl" | "µl" => Some(UnitFactor {
            dimension: Dimension::Volume,
            to_base: 1.0,
            canonical: "uL",
        }),
        "ml" => Some(UnitFactor {
            dimension: Dimension::Volume,
            to_base: 1e3,
            canonical: "mL",
        }),
        "l" => Some(UnitFactor {
            dimension: Dimension::Volume,
            to_base: 1e6,
            canonical: "L",
        }),
        _ => None,
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum DoseUnitPayload {
    /// Deterministic same-dimension unit conversion verification (`mcg <-> mg <-> g`, `mL <-> L`).
    UnitConvert {
        value: f64,
        from_unit: String,
        to_unit: String,
        expected_value: f64,
        #[serde(default)]
        tolerance: Option<f64>,
    },
    /// Deterministic weight-based dose arithmetic verification (`weight_kg * dose_per_kg`).
    WeightDose {
        weight_kg: f64,
        dose_per_kg: f64,
        dose_unit: String,
        #[serde(default)]
        doses_per_day: Option<f64>,
        #[serde(default)]
        expected_single_dose: Option<f64>,
        #[serde(default)]
        expected_daily_dose: Option<f64>,
        expected_unit: String,
        #[serde(default)]
        tolerance: Option<f64>,
    },
}

/// Kernel Slot 1 (`CheckEvaluator` / `CustomCheckHandler`):
/// Pure synchronous, deterministic clinical unit-conversion and weight-based dose arithmetic checker.
///
/// Never performs clinical diagnosis or symptom reasoning; strictly verifies objective arithmetic
/// and unit dimensional consistency, never failing open.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClinicalDoseUnitEvaluator;

impl CustomCheckHandler for ClinicalDoseUnitEvaluator {
    fn evaluate_custom(
        &self,
        id: &str,
        _name: &str,
        source_rel_path: Option<&str>,
        payload: &Value,
        source_root: Option<&SourceRoot>,
    ) -> CheckResult {
        let parsed: DoseUnitPayload = match serde_json::from_value(payload.clone()) {
            Ok(p) => p,
            Err(err) => {
                return build_result(
                    id,
                    CheckStatus::Unverified,
                    source_rel_path,
                    format!("clinical_dose_unit 参数不完整或格式无效: {err}"),
                );
            }
        };

        let mut res = match parsed {
            DoseUnitPayload::UnitConvert {
                value,
                from_unit,
                to_unit,
                expected_value,
                tolerance,
            } => evaluate_unit_convert(
                id,
                source_rel_path,
                value,
                &from_unit,
                &to_unit,
                expected_value,
                tolerance,
            ),
            DoseUnitPayload::WeightDose {
                weight_kg,
                dose_per_kg,
                dose_unit,
                doses_per_day,
                expected_single_dose,
                expected_daily_dose,
                expected_unit,
                tolerance,
            } => evaluate_weight_dose(
                id,
                source_rel_path,
                weight_kg,
                dose_per_kg,
                &dose_unit,
                doses_per_day,
                expected_single_dose,
                expected_daily_dose,
                &expected_unit,
                tolerance,
            ),
        };

        // When the caller anchors a custom check to a primary source file, compute live SHA-256
        // through the same `LiveSourceSha256` contract used by LuoYin's TOCTOU seal-time gate.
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

fn evaluate_unit_convert(
    id: &str,
    source_rel_path: Option<&str>,
    value: f64,
    from_unit_raw: &str,
    to_unit_raw: &str,
    expected_value: f64,
    tolerance: Option<f64>,
) -> CheckResult {
    if !is_valid_non_negative(value) || !is_valid_non_negative(expected_value) {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            "unit_convert 要求 value 与 expected_value 为有限非负数".to_string(),
        );
    }
    if let Some(tol) = tolerance
        && !is_valid_non_negative(tol)
    {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            "tolerance 必须为有限非负数".to_string(),
        );
    }

    let Some(from_u) = parse_unit(from_unit_raw) else {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            format!("未识别的来源单位 '{from_unit_raw}'"),
        );
    };
    let Some(to_u) = parse_unit(to_unit_raw) else {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            format!("未识别的目标单位 '{to_unit_raw}'"),
        );
    };

    if from_u.dimension != to_u.dimension {
        return build_result(
            id,
            CheckStatus::Fail,
            source_rel_path,
            format!(
                "跨量纲换算阻断: {} ({:?}) 无法直接换算为 {} ({:?})",
                from_u.canonical, from_u.dimension, to_u.canonical, to_u.dimension
            ),
        );
    }

    let computed = value * (from_u.to_base / to_u.to_base);
    match check_tolerance_policy(computed, expected_value, tolerance) {
        Ok(true) => build_result(
            id,
            CheckStatus::Pass,
            source_rel_path,
            format!(
                "{} {} = {} {} (expected {})",
                fmt_num(value),
                from_u.canonical,
                fmt_num(computed),
                to_u.canonical,
                fmt_num(expected_value)
            ),
        ),
        Ok(false) => build_result(
            id,
            CheckStatus::Fail,
            source_rel_path,
            format!(
                "单位换算不匹配: {} {} 实际为 {} {}，但声明为 {} {}",
                fmt_num(value),
                from_u.canonical,
                fmt_num(computed),
                to_u.canonical,
                fmt_num(expected_value),
                to_u.canonical
            ),
        ),
        Err(policy_msg) => build_result(id, CheckStatus::Fail, source_rel_path, policy_msg),
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_weight_dose(
    id: &str,
    source_rel_path: Option<&str>,
    weight_kg: f64,
    dose_per_kg: f64,
    dose_unit_raw: &str,
    doses_per_day: Option<f64>,
    expected_single_dose: Option<f64>,
    expected_daily_dose: Option<f64>,
    expected_unit_raw: &str,
    tolerance: Option<f64>,
) -> CheckResult {
    if !is_valid_positive(weight_kg) || !is_valid_positive(dose_per_kg) {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            "weight_dose 要求 weight_kg 与 dose_per_kg 为有限正数".to_string(),
        );
    }
    if expected_daily_dose.is_some() && doses_per_day.is_none() {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            "核对 expected_daily_dose 时必须提供 doses_per_day，不能隐式假定每日 1 次".to_string(),
        );
    }
    let freq = doses_per_day.unwrap_or(1.0);
    if !is_valid_positive(freq) {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            "doses_per_day 必须为有限正数".to_string(),
        );
    }
    if expected_single_dose.is_none() && expected_daily_dose.is_none() {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            "weight_dose 至少须提供 expected_single_dose 或 expected_daily_dose 之一".to_string(),
        );
    }
    if expected_single_dose.is_some_and(|v| !is_valid_non_negative(v))
        || expected_daily_dose.is_some_and(|v| !is_valid_non_negative(v))
        || tolerance.is_some_and(|t| !is_valid_non_negative(t))
    {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            "expected 剂量与 tolerance 必须为有限非负数".to_string(),
        );
    }

    let Some(dose_u) = parse_unit(dose_unit_raw) else {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            format!("未识别的剂量单位 '{dose_unit_raw}'"),
        );
    };
    let Some(exp_u) = parse_unit(expected_unit_raw) else {
        return build_result(
            id,
            CheckStatus::Unverified,
            source_rel_path,
            format!("未识别的目标单位 '{expected_unit_raw}'"),
        );
    };
    if dose_u.dimension != exp_u.dimension {
        return build_result(
            id,
            CheckStatus::Fail,
            source_rel_path,
            format!(
                "跨量纲剂量核对阻断: {} ({:?}) 与 {} ({:?}) 量纲不一致",
                dose_u.canonical, dose_u.dimension, exp_u.canonical, exp_u.dimension
            ),
        );
    }

    let factor = dose_u.to_base / exp_u.to_base;
    let single = weight_kg * dose_per_kg * factor;
    let daily = single * freq;

    if let Some(exp_single) = expected_single_dose {
        match check_tolerance_policy(single, exp_single, tolerance) {
            Ok(true) => {}
            Ok(false) => {
                return build_result(
                    id,
                    CheckStatus::Fail,
                    source_rel_path,
                    format!(
                        "单次剂量不匹配: {} kg × {} {}/kg = {} {}，但声明为 {} {}",
                        fmt_num(weight_kg),
                        fmt_num(dose_per_kg),
                        dose_u.canonical,
                        fmt_num(single),
                        exp_u.canonical,
                        fmt_num(exp_single),
                        exp_u.canonical
                    ),
                );
            }
            Err(policy_msg) => {
                return build_result(id, CheckStatus::Fail, source_rel_path, policy_msg);
            }
        }
    }
    if let Some(exp_daily) = expected_daily_dose {
        match check_tolerance_policy(daily, exp_daily, tolerance) {
            Ok(true) => {}
            Ok(false) => {
                return build_result(
                    id,
                    CheckStatus::Fail,
                    source_rel_path,
                    format!(
                        "日总剂量不匹配: {} {} × {}/day = {} {}，但声明为 {} {}",
                        fmt_num(single),
                        exp_u.canonical,
                        fmt_num(freq),
                        fmt_num(daily),
                        exp_u.canonical,
                        fmt_num(exp_daily),
                        exp_u.canonical
                    ),
                );
            }
            Err(policy_msg) => {
                return build_result(id, CheckStatus::Fail, source_rel_path, policy_msg);
            }
        }
    }

    build_result(
        id,
        CheckStatus::Pass,
        source_rel_path,
        format!(
            "{} kg × {} {}/kg => single={} {}, daily={} {} ({}/day)",
            fmt_num(weight_kg),
            fmt_num(dose_per_kg),
            dose_u.canonical,
            fmt_num(single),
            exp_u.canonical,
            fmt_num(daily),
            exp_u.canonical,
            fmt_num(freq)
        ),
    )
}

fn is_valid_non_negative(v: f64) -> bool {
    v.is_finite() && v >= 0.0
}

fn is_valid_positive(v: f64) -> bool {
    v.is_finite() && v > 0.0
}

fn check_tolerance_policy(
    computed: f64,
    expected: f64,
    custom_abs_tol: Option<f64>,
) -> Result<bool, String> {
    let diff = (computed - expected).abs();
    let scale = computed.abs().max(expected.abs());
    let max_allowed = (scale * MAX_POLICY_REL_TOLERANCE).max(MAX_POLICY_ABS_FLOOR);
    let rounding_slack = (scale * f64::EPSILON * 8.0).max(1e-12);
    match custom_abs_tol {
        Some(tol) if tol > max_allowed => Err(format!(
            "tolerance 超出评估器策略上限（声明 ±{tol} > 策略上限 ±{}），禁止放宽确定性门禁",
            fmt_num(max_allowed)
        )),
        Some(tol) => Ok(diff <= tol + rounding_slack),
        None => {
            let default_tol = (scale * DEFAULT_REL_TOLERANCE).max(DEFAULT_ABS_FLOOR);
            Ok(diff <= default_tol + rounding_slack)
        }
    }
}

fn fmt_num(v: f64) -> String {
    if (v - v.round()).abs() < 1e-12 && v.abs() < 1e15 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.6}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn eval(payload: Value) -> CheckResult {
        ClinicalDoseUnitEvaluator.evaluate_custom(
            "dose-1",
            CLINICAL_DOSE_UNIT_EVALUATOR_NAME,
            None,
            &payload,
            None,
        )
    }

    #[test]
    fn unit_convert_passes_for_exact_mass_and_volume() {
        let r1 = eval(json!({
            "mode": "unit_convert",
            "value": 250.0,
            "from_unit": "mcg",
            "to_unit": "mg",
            "expected_value": 0.25
        }));
        assert_eq!(r1.status, CheckStatus::Pass);

        let r2 = eval(json!({
            "mode": "unit_convert",
            "value": 1.5,
            "from_unit": "L",
            "to_unit": "mL",
            "expected_value": 1500.0
        }));
        assert_eq!(r2.status, CheckStatus::Pass);
    }

    #[test]
    fn unit_convert_fails_on_cross_dimension_or_mismatch() {
        let cross = eval(json!({
            "mode": "unit_convert",
            "value": 500.0,
            "from_unit": "mg",
            "to_unit": "mL",
            "expected_value": 0.5
        }));
        assert_eq!(cross.status, CheckStatus::Fail);

        let wrong = eval(json!({
            "mode": "unit_convert",
            "value": 500.0,
            "from_unit": "mg",
            "to_unit": "g",
            "expected_value": 5.0
        }));
        assert_eq!(wrong.status, CheckStatus::Fail);
    }

    #[test]
    fn weight_dose_verifies_single_and_daily_with_unit_conversion() {
        let pass = eval(json!({
            "mode": "weight_dose",
            "weight_kg": 20.0,
            "dose_per_kg": 15.0,
            "dose_unit": "mg",
            "doses_per_day": 3.0,
            "expected_single_dose": 0.3,
            "expected_daily_dose": 0.9,
            "expected_unit": "g"
        }));
        assert_eq!(pass.status, CheckStatus::Pass);

        let fail_daily = eval(json!({
            "mode": "weight_dose",
            "weight_kg": 20.0,
            "dose_per_kg": 15.0,
            "dose_unit": "mg",
            "doses_per_day": 3.0,
            "expected_single_dose": 300.0,
            "expected_daily_dose": 1200.0,
            "expected_unit": "mg"
        }));
        assert_eq!(fail_daily.status, CheckStatus::Fail);
    }

    #[test]
    fn missing_or_unknown_fields_return_unverified_never_fail_open() {
        let missing_expected = eval(json!({
            "mode": "weight_dose",
            "weight_kg": 60.0,
            "dose_per_kg": 5.0,
            "dose_unit": "mg",
            "expected_unit": "mg"
        }));
        assert_eq!(missing_expected.status, CheckStatus::Unverified);

        let unknown_unit = eval(json!({
            "mode": "unit_convert",
            "value": 10.0,
            "from_unit": "tablet",
            "to_unit": "mg",
            "expected_value": 100.0
        }));
        assert_eq!(unknown_unit.status, CheckStatus::Unverified);

        let typo_field = eval(json!({
            "mode": "unit_convert",
            "value": 10.0,
            "from_unit": "mg",
            "to_unit": "g",
            "expected_val": 0.01
        }));
        assert_eq!(typo_field.status, CheckStatus::Unverified);
    }

    #[test]
    fn tolerance_policy_missing_frequency_and_float_rounding_are_safe() {
        let huge_tolerance = eval(json!({
            "mode": "weight_dose",
            "weight_kg": 20.0,
            "dose_per_kg": 15.0,
            "dose_unit": "mg",
            "doses_per_day": 3.0,
            "expected_daily_dose": 2000.0,
            "expected_unit": "mg",
            "tolerance": 2000.0
        }));
        assert_eq!(huge_tolerance.status, CheckStatus::Fail);

        let missing_frequency = eval(json!({
            "mode": "weight_dose",
            "weight_kg": 20.0,
            "dose_per_kg": 15.0,
            "dose_unit": "mg",
            "expected_daily_dose": 300.0,
            "expected_unit": "mg"
        }));
        assert_eq!(missing_frequency.status, CheckStatus::Unverified);

        let zero_tolerance_rounding = eval(json!({
            "mode": "weight_dose",
            "weight_kg": 20.0,
            "dose_per_kg": 15.0,
            "dose_unit": "mg",
            "doses_per_day": 3.0,
            "expected_single_dose": 0.3,
            "expected_daily_dose": 0.9,
            "expected_unit": "g",
            "tolerance": 0.0
        }));
        assert_eq!(zero_tolerance_rounding.status, CheckStatus::Pass);
    }

    #[test]
    fn source_rel_path_populates_live_sha256_or_downgrades_to_unverified() {
        let dir = std::env::temp_dir().join(format!("cos-dose-src-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("orders.txt"), "amoxicillin 15 mg/kg TID\n").unwrap();
        let root = SourceRoot::new(&dir).unwrap();

        let payload = json!({
            "mode": "unit_convert",
            "value": 250.0,
            "from_unit": "mcg",
            "to_unit": "mg",
            "expected_value": 0.25
        });
        let anchored = ClinicalDoseUnitEvaluator.evaluate_custom(
            "u-src",
            CLINICAL_DOSE_UNIT_EVALUATOR_NAME,
            Some("orders.txt"),
            &payload,
            Some(&root),
        );
        assert_eq!(anchored.status, CheckStatus::Pass);
        assert!(
            anchored
                .source_sha256
                .as_deref()
                .is_some_and(|s| s.len() == 64)
        );

        let missing_src = ClinicalDoseUnitEvaluator.evaluate_custom(
            "u-miss",
            CLINICAL_DOSE_UNIT_EVALUATOR_NAME,
            Some("missing.txt"),
            &payload,
            Some(&root),
        );
        assert_eq!(missing_src.status, CheckStatus::Unverified);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
