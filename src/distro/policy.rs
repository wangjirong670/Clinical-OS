use luoyin_ledger::{GatePolicy, GatePolicyContext, PostingKind};
use luoyin_runtime::{Tool, ToolPolicy};

/// Clinical extension trailer key for optional encounter classification.
pub const TRAILER_CLINICAL_ENCOUNTER: &str = "X-Clinical-Encounter";

/// Allowed canonical values for `X-Clinical-Encounter` when supplied.
pub const ALLOWED_CLINICAL_ENCOUNTERS: &[&str] = &[
    "outpatient",
    "follow-up",
    "inpatient",
    "emergency",
    "consultation",
];

/// Kernel Slot 2 (LSM-style restrict-only `GatePolicy` for Clinical-OS).
///
/// Runs only AFTER every LuoYin kernel physical invariant has already succeeded (CAS, monotonic
/// history, live TOCTOU SHA-256 verification, three-light gate, trailer validation, conflict-free
/// ODB merge). Can ONLY tighten admission and can NEVER override a kernel `FAIL` block.
///
/// Enforced clinical audit baselines:
/// 1. If `X-Clinical-Encounter` is provided, its value must belong to [`ALLOWED_CLINICAL_ENCOUNTERS`].
/// 2. If `Posting-Kind` is `correction` (red-ink reversal), commit `body` must be non-empty to
///    record the objective rationale for the correction.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClinicalGatePolicy;

/// Clinical distro tool-admission policy.
///
/// The kernel exposes every MCP proxy with a truthful local `ReadOnly` access
/// classification for its observation bus; the clinical distribution is
/// stricter and only exposes externally declared read-only MCP tools to the
/// main model. This is a distro policy decision, not a kernel capability.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClinicalToolPolicy;

fn mcp_tool_admitted(name: &str, read_only_hint: bool) -> bool {
    !name.starts_with("mcp__") || read_only_hint
}

impl ToolPolicy for ClinicalToolPolicy {
    fn admit(&self, tool: &dyn Tool) -> Result<(), String> {
        if mcp_tool_admitted(tool.name(), tool.subagent_read_only_allowed()) {
            Ok(())
        } else {
            Err(format!(
                "Clinical-OS 仅暴露显式声明 readOnlyHint=true 的 MCP 观察工具：{}",
                tool.name()
            ))
        }
    }
}

impl GatePolicy for ClinicalGatePolicy {
    fn check_merge(&self, ctx: &GatePolicyContext<'_>) -> Result<(), String> {
        for (key, value) in &ctx.request.extra_trailers {
            if key.eq_ignore_ascii_case(TRAILER_CLINICAL_ENCOUNTER) {
                let normalized = value.trim();
                if !ALLOWED_CLINICAL_ENCOUNTERS.contains(&normalized) {
                    return Err(format!(
                        "临床门禁阻断: {TRAILER_CLINICAL_ENCOUNTER} 值 '{normalized}' 非法，允许值: {}",
                        ALLOWED_CLINICAL_ENCOUNTERS.join(", ")
                    ));
                }
            }
        }

        if ctx.request.kind == PostingKind::Correction {
            let has_rationale = ctx
                .request
                .body
                .as_deref()
                .map(str::trim)
                .is_some_and(|b| !b.is_empty());
            if !has_rationale {
                return Err(
                    "临床门禁阻断: 红字冲正 (Posting-Kind: correction) 必须在 commit body 中写明客观冲正依据"
                        .to_string(),
                );
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use luoyin_ledger::{ConfirmMergeRequest, VerifyReport};

    use super::*;

    fn dummy_oid() -> String {
        "0000000000000000000000000000000000000000".to_string()
    }

    fn run_policy(req: &ConfirmMergeRequest) -> Result<(), String> {
        let report = VerifyReport::from_results(dummy_oid(), Vec::new(), Vec::new());
        let ctx = GatePolicyContext {
            branch_name: "draft-1",
            main_head: "0000000000000000000000000000000000000000",
            branch_head: "1111111111111111111111111111111111111111",
            request: req,
            report: &report,
            diffs: &[],
        };
        ClinicalGatePolicy.check_merge(&ctx)
    }

    fn base_request(kind: PostingKind) -> ConfirmMergeRequest {
        // Construct via temporary repo OID by using ConfirmMergeRequest::new with zero OID isn't
        // direct without gix, so test end-to-end through LedgerRepo in integration tests too;
        // here we extract an ObjectId cleanly via LedgerRepo::init in tempdir.
        let dir = std::env::temp_dir().join(format!("cos-policy-test-{}", uuid::Uuid::new_v4()));
        let repo = luoyin_ledger::LedgerRepo::init(&dir).expect("init temp repo");
        let head = repo.main_head_oid().expect("main head");
        let _ = std::fs::remove_dir_all(&dir);
        ConfirmMergeRequest::new(
            "draft-1",
            head,
            head,
            kind,
            "2026-12-21T10:00:00Z",
            "clinician-1",
            "test subject",
        )
    }

    #[test]
    fn allows_entry_without_or_with_valid_clinical_encounter() {
        let req = base_request(PostingKind::Entry);
        assert!(run_policy(&req).is_ok());

        let req_ok = req.with_extra_trailer(TRAILER_CLINICAL_ENCOUNTER, "outpatient");
        assert!(run_policy(&req_ok).is_ok());
    }

    #[test]
    fn blocks_invalid_clinical_encounter_value() {
        let req = base_request(PostingKind::Entry)
            .with_extra_trailer(TRAILER_CLINICAL_ENCOUNTER, "unknown-visit-type");
        let err = run_policy(&req).expect_err("must reject invalid encounter");
        assert!(err.contains(TRAILER_CLINICAL_ENCOUNTER));
    }

    #[test]
    fn correction_requires_non_empty_body_rationale() {
        let mut req = base_request(PostingKind::Correction);
        assert!(run_policy(&req).is_err());

        req.body = Some("   \n\t ".to_string());
        assert!(run_policy(&req).is_err());

        req.body = Some("原化验单录入小数点错位，核对原始报告后红字冲正。".to_string());
        assert!(run_policy(&req).is_ok());
    }

    #[test]
    fn clinical_tool_policy_only_exposes_explicitly_read_only_mcp_tools() {
        assert!(mcp_tool_admitted("mcp__lab__read_result", true));
        assert!(!mcp_tool_admitted("mcp__lab__write_result", false));
        assert!(mcp_tool_admitted("calc", false));
    }
}
