pub mod doctor;
pub mod evaluators;
pub mod formulas;
pub mod policy;
pub mod profile;
pub mod server;

use std::sync::Arc;

use luoyin_daemon::{DaemonConfig, DaemonEngine};
use luoyin_ledger::{CustomCheckHandler, GatePolicy};
use luoyin_runtime::Provider;

pub use doctor::{
    DoctorLedgersSection, DoctorPluginsSection, DoctorProviderSection, DoctorReport,
    collect_doctor_report,
};
pub use evaluators::{CLINICAL_DOSE_UNIT_EVALUATOR_NAME, ClinicalDoseUnitEvaluator};
pub use formulas::{CLINICAL_FORMULAS_EVALUATOR_NAME, ClinicalFormulasEvaluator};
pub use policy::{
    ALLOWED_CLINICAL_ENCOUNTERS, ClinicalGatePolicy, ClinicalToolPolicy,
    TRAILER_CLINICAL_ENCOUNTER,
};
pub use profile::{
    CLINICAL_DEFAULT_ACTOR_EMAIL, CLINICAL_DEFAULT_ACTOR_NAME, CLINICAL_DISTRO_NAME,
    CLINICAL_OPERATOR_FILENAME, CLINICAL_ROLE_HEADER, apply_clinical_defaults,
    clinical_default_actor, clinical_runtime_profile,
};
pub use server::{build_clinical_router, run_clinical_serve};

/// Return the default Kernel Slot 1 (`CheckEvaluator`) handlers for Clinical-OS v1.0.
pub fn clinical_custom_evaluators() -> Vec<(String, Arc<dyn CustomCheckHandler>)> {
    vec![
        (
            CLINICAL_DOSE_UNIT_EVALUATOR_NAME.to_string(),
            Arc::new(ClinicalDoseUnitEvaluator),
        ),
        (
            CLINICAL_FORMULAS_EVALUATOR_NAME.to_string(),
            Arc::new(ClinicalFormulasEvaluator),
        ),
    ]
}

/// Return the default Kernel Slot 2 (`GatePolicy`) for Clinical-OS v1.0.
pub fn clinical_gate_policy() -> Arc<dyn GatePolicy> {
    Arc::new(ClinicalGatePolicy)
}

/// Return the clinical distribution's restrict-only tool admission policy.
pub fn clinical_tool_policy() -> Arc<dyn luoyin_runtime::ToolPolicy> {
    Arc::new(ClinicalToolPolicy)
}

/// Assemble a [`DaemonEngine`] pre-configured with Clinical-OS defaults and both Kernel slots.
pub fn build_clinical_engine(
    mut config: DaemonConfig,
    provider: Arc<dyn Provider>,
) -> Arc<DaemonEngine> {
    apply_clinical_defaults(&mut config);
    DaemonEngine::with_extensions_and_tool_policy(
        config,
        provider,
        clinical_custom_evaluators(),
        clinical_gate_policy(),
        Vec::new(),
        Some(clinical_tool_policy()),
    )
}
