use luoyin_daemon::DaemonConfig;
use luoyin_ledger::ActorIdentity;
use luoyin_runtime::RuntimeProfile;

/// Distribution display name.
pub const CLINICAL_DISTRO_NAME: &str = "Clinical-OS";

/// Operator preference filename read from `<data_dir>/CLINICIAN.md` (human-written only).
pub const CLINICAL_OPERATOR_FILENAME: &str = "CLINICIAN.md";

/// Default Git commit author identity for clinical ledgers.
pub const CLINICAL_DEFAULT_ACTOR_NAME: &str = "clinical-os";
pub const CLINICAL_DEFAULT_ACTOR_EMAIL: &str = "clinical-os@local";

/// Minimal, objective clinical distribution header injected at the top of the static system prefix.
///
/// Strictly follows the kernel anti-coaching rule: states only objective workspace identity and
/// physical boundaries without workflow scripts, draft templates, or tool-ordering instructions.
pub const CLINICAL_ROLE_HEADER: &str = "\
You are operating inside Clinical-OS, a clinical distribution built on the LuoYin deterministic fact-ledger kernel.\n\
\n\
Clinical workspace boundaries:\n\
- Clinical records are drafted on isolated working branches (`BranchHandle`); `refs/heads/main` is sealed only by human confirm-and-record via `MainGate`.\n\
- In `ledger_propose`, `kind: \"custom\"` with `name: \"clinical_dose_unit\"` accepts deterministic `payload` schemas (optional `tolerance` may only tighten, never exceed the evaluator policy cap):\n\
  1) `{\"mode\":\"unit_convert\",\"value\":<num>,\"from_unit\":\"ng|mcg|mg|g|kg|uL|mL|L\",\"to_unit\":\"...\",\"expected_value\":<num>,\"tolerance\"?:<num>}`\n\
  2) `{\"mode\":\"weight_dose\",\"weight_kg\":<num>,\"dose_per_kg\":<num>,\"dose_unit\":\"...\",\"doses_per_day\"?:<num>,\"expected_single_dose\"?:<num>,\"expected_daily_dose\"?:<num>,\"expected_unit\":\"...\",\"tolerance\"?:<num>}`\n\
- In `ledger_propose`, `kind: \"custom\"` with `name: \"clinical_formulas\"` accepts deterministic `payload` schemas (optional `tolerance` may only tighten, never exceed the evaluator policy cap; eGFR is for adults >= 18):\n\
  1) `{\"mode\":\"bmi\",\"weight_kg\":<num>,\"height_cm\":<num>,\"expected_bmi\":<num>,\"tolerance\"?:<num>}`\n\
  2) `{\"mode\":\"bsa_mosteller\",\"weight_kg\":<num>,\"height_cm\":<num>,\"expected_bsa\":<num>,\"tolerance\"?:<num>}`\n\
  3) `{\"mode\":\"crcl_cockcroft_gault\",\"age_years\":<num>,\"weight_kg\":<num>,\"scr_value\":<num>,\"scr_unit\":\"mg/dL|umol/L\",\"sex\":\"male|female\",\"expected_crcl\":<num>,\"tolerance\"?:<num>}`\n\
  4) `{\"mode\":\"egfr_ckd_epi_2021\",\"age_years\":<num>,\"scr_value\":<num>,\"scr_unit\":\"mg/dL|umol/L\",\"sex\":\"male|female\",\"expected_egfr\":<num>,\"tolerance\"?:<num>}`.";

/// Build the default [`RuntimeProfile`] for Clinical-OS (`CLINICIAN.md` + clinical role header).
pub fn clinical_runtime_profile() -> RuntimeProfile {
    RuntimeProfile::default()
        .with_role_header(CLINICAL_ROLE_HEADER)
        .with_operator_filename(Some(CLINICAL_OPERATOR_FILENAME))
}

/// Build the default clinical [`ActorIdentity`].
pub fn clinical_default_actor() -> ActorIdentity {
    ActorIdentity {
        name: CLINICAL_DEFAULT_ACTOR_NAME.to_string(),
        email: CLINICAL_DEFAULT_ACTOR_EMAIL.to_string(),
    }
}

/// Apply Clinical-OS distribution defaults onto a [`DaemonConfig`] without overwriting
/// explicitly customized operator filenames or role headers.
pub fn apply_clinical_defaults(config: &mut DaemonConfig) {
    if config.profile.role_header.is_none() {
        config.profile = config
            .profile
            .clone()
            .with_role_header(CLINICAL_ROLE_HEADER);
    }
    if config.profile.operator_filename.as_deref()
        == Some(luoyin_runtime::DEFAULT_OPERATOR_FILENAME)
    {
        config.profile = config
            .profile
            .clone()
            .with_operator_filename(Some(CLINICAL_OPERATOR_FILENAME));
    }
    if config.default_actor == ActorIdentity::default() {
        config.default_actor = clinical_default_actor();
    }
    config.enable_plugin_author = true;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clinical_profile_uses_clinician_md_and_role_header() {
        let profile = clinical_runtime_profile();
        assert_eq!(
            profile.operator_filename.as_deref(),
            Some(CLINICAL_OPERATOR_FILENAME)
        );
        assert!(
            profile
                .role_header
                .as_deref()
                .is_some_and(|h| h.contains("Clinical-OS"))
        );
    }

    #[test]
    fn apply_clinical_defaults_sets_clinician_and_plugin_author() {
        let mut cfg = DaemonConfig::default();
        apply_clinical_defaults(&mut cfg);
        assert_eq!(
            cfg.profile.operator_filename.as_deref(),
            Some("CLINICIAN.md")
        );
        assert_eq!(cfg.default_actor.name, CLINICAL_DEFAULT_ACTOR_NAME);
        assert_eq!(cfg.default_actor.email, CLINICAL_DEFAULT_ACTOR_EMAIL);
        assert!(cfg.enable_plugin_author);
    }
}
