use luoyin_daemon::{
    DaemonEngine, LEDGER_ABI_VERSION, LedgerSummary, OperatorInstructionsView, PluginSummary,
    ProbeProviderInput, ProviderConfigView, SourceMountsOverview,
};
use luoyin_runtime::{PluginDiagnostic, ProviderProbeResult};
use serde::Serialize;

use super::profile::CLINICAL_DISTRO_NAME;

/// Provider health section of [`DoctorReport`] (strictly redacted; never exposes plaintext keys).
#[derive(Debug, Clone, Serialize)]
pub struct DoctorProviderSection {
    pub config: ProviderConfigView,
    pub probe: ProviderProbeResult,
}

/// Plugins and MCP observation bus section of [`DoctorReport`].
#[derive(Debug, Clone, Serialize)]
pub struct DoctorPluginsSection {
    pub plugins: Vec<PluginSummary>,
    pub diagnostics: Vec<PluginDiagnostic>,
    pub mcp_enabled: bool,
    pub mcp_tool_count: usize,
    pub mcp_warnings: Vec<String>,
}

/// Ledgers health section of [`DoctorReport`] (stale locks + `main` monotonicity).
#[derive(Debug, Clone, Serialize)]
pub struct DoctorLedgersSection {
    pub data_dir_configured: bool,
    pub ledgers: Vec<LedgerSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Five-section read-only diagnostic report shared by `GET /api/doctor` and CLI `/doctor`.
///
/// Hard invariant: strictly read-only — NEVER creates directories, modifies configs, clears lock
/// files, or echoes plaintext API keys.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub distro: &'static str,
    pub distro_version: &'static str,
    pub kernel_abi_version: &'static str,
    pub provider: DoctorProviderSection,
    pub sources: SourceMountsOverview,
    pub plugins: DoctorPluginsSection,
    pub clinician: OperatorInstructionsView,
    pub ledgers: DoctorLedgersSection,
}

/// Collect the five-section read-only clinical diagnostic report without mutating disk state.
pub async fn collect_doctor_report(
    engine: &DaemonEngine,
    ledger_id: Option<&str>,
    branch: Option<&str>,
    session_id: Option<&str>,
) -> DoctorReport {
    let provider_config = engine.provider_config_view();
    let probe = match engine.probe_provider(ProbeProviderInput::default()).await {
        Ok(res) => res,
        Err(err) => ProviderProbeResult {
            reachable: false,
            models: Vec::new(),
            matched_model: None,
            error: Some(err.to_string()),
        },
    };

    let sources = engine.list_source_mounts();
    let ws = engine.workspace_status();
    let clinician = engine.read_operator_instructions(ledger_id, branch, session_id);

    let ledgers = if ws.data_dir_configured {
        match engine.list_ledgers() {
            Ok(list) => DoctorLedgersSection {
                data_dir_configured: true,
                ledgers: list,
                error: None,
            },
            Err(err) => DoctorLedgersSection {
                data_dir_configured: true,
                ledgers: Vec::new(),
                error: Some(err.to_string()),
            },
        }
    } else {
        DoctorLedgersSection {
            data_dir_configured: false,
            ledgers: Vec::new(),
            error: None,
        }
    };

    DoctorReport {
        ok: true,
        distro: CLINICAL_DISTRO_NAME,
        distro_version: env!("CARGO_PKG_VERSION"),
        kernel_abi_version: LEDGER_ABI_VERSION,
        provider: DoctorProviderSection {
            config: provider_config,
            probe,
        },
        sources,
        plugins: DoctorPluginsSection {
            plugins: ws.plugins,
            diagnostics: ws.plugin_diagnostics,
            mcp_enabled: ws.mcp_enabled,
            mcp_tool_count: ws.mcp_tool_count,
            mcp_warnings: ws.mcp_warnings,
        },
        clinician,
        ledgers,
    }
}
