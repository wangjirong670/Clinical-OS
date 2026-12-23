use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use clinical_os::distro::{
    CLINICAL_DISTRO_NAME, CLINICAL_DOSE_UNIT_EVALUATOR_NAME, CLINICAL_FORMULAS_EVALUATOR_NAME,
    CLINICAL_OPERATOR_FILENAME, ClinicalToolPolicy, TRAILER_CLINICAL_ENCOUNTER,
    build_clinical_engine, build_clinical_router,
};
use luoyin_daemon::{
    ChatTurnInput, DaemonConfig, DaemonError, DaemonProviderSpec, DaemonState, EchoMockProvider,
    MergeBranchInput, SaveProposalInput,
};
use luoyin_ledger::{CheckSpec, CheckStatus, LedgerError};
use luoyin_runtime::{
    ChatMessage, ChatRequestOptions, FinishReason, Provider, StreamEvent, Tool, ToolAccess,
    ToolContext, ToolDefinitionSpec, ToolOutput, ToolRegistry, build_mcp_tool_name,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("cos-v1-e2e-{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn mock_engine(data_dir: PathBuf) -> Arc<luoyin_daemon::DaemonEngine> {
    let cfg = DaemonConfig {
        data_dir: Some(data_dir),
        provider: DaemonProviderSpec::Mock {
            model: "mock".to_string(),
        },
        ..DaemonConfig::default()
    };
    build_clinical_engine(cfg, Arc::new(EchoMockProvider))
}

#[test]
fn slot1_clinical_dose_unit_blocks_wrong_dose_and_seals_verified_dose() {
    let tmp = TempDir::new("slot1");
    let engine = mock_engine(tmp.path.join("data"));

    let ledger = engine
        .create_ledger("peds-dose-case")
        .expect("create ledger");
    engine
        .create_branch(&ledger.ledger_id, "rx-draft")
        .expect("create branch");
    engine
        .write_branch_file(
            &ledger.ledger_id,
            "rx-draft",
            "orders.md",
            Some("Patient 20 kg, 15 mg/kg TID -> 300 mg single / 900 mg daily.".to_string()),
            false,
            None,
        )
        .expect("write draft");

    // 1) Wrong daily dose claim -> FAIL hard block even with acknowledge_unverified=true.
    engine
        .save_proposal_draft(
            &ledger.ledger_id,
            "rx-draft",
            SaveProposalInput {
                kind: "entry".to_string(),
                occurred_at: "2026-12-21T09:00:00Z".to_string(),
                corrects_commit: None,
                summary: "wrong daily dose check".to_string(),
                claims: vec![CheckSpec::Custom {
                    id: "dose-bad".to_string(),
                    name: CLINICAL_DOSE_UNIT_EVALUATOR_NAME.to_string(),
                    source_rel_path: None,
                    payload: json!({
                        "mode": "weight_dose",
                        "weight_kg": 20.0,
                        "dose_per_kg": 15.0,
                        "dose_unit": "mg",
                        "doses_per_day": 3.0,
                        "expected_single_dose": 300.0,
                        "expected_daily_dose": 1500.0,
                        "expected_unit": "mg"
                    }),
                }],
            },
        )
        .expect("save bad proposal");

    let bad_preview = engine
        .preview_branch(&ledger.ledger_id, "rx-draft", true)
        .expect("preview bad");
    assert_eq!(
        bad_preview.report.as_ref().unwrap().overall_status,
        CheckStatus::Fail
    );

    let err = engine
        .confirm_and_merge_branch(
            &ledger.ledger_id,
            "rx-draft",
            MergeBranchInput {
                expected_branch_head: bad_preview.preview.branch_head.clone(),
                expected_main_head: bad_preview.preview.main_head.clone(),
                kind: "entry".to_string(),
                occurred_at: "2026-12-21T09:00:00Z".to_string(),
                corrects_commit: None,
                subject: "attempt bad dose".to_string(),
                body: None,
                confirmed_by: Some("dr-wang".to_string()),
                session_ref: None,
                extra_trailers: Vec::new(),
                acknowledge_unverified: true,
                delete_branch: true,
            },
        )
        .expect_err("FAIL must block merge even with ack_unverified");
    assert!(matches!(
        err,
        DaemonError::Ledger(LedgerError::VerificationFailed(_))
    ));

    // 2) Correct dose + unit conversion claims -> PASS and seal onto main.
    engine
        .save_proposal_draft(
            &ledger.ledger_id,
            "rx-draft",
            SaveProposalInput {
                kind: "entry".to_string(),
                occurred_at: "2026-12-21T09:05:00Z".to_string(),
                corrects_commit: None,
                summary: "verified pediatric dosing".to_string(),
                claims: vec![
                    CheckSpec::Custom {
                        id: "dose-ok".to_string(),
                        name: CLINICAL_DOSE_UNIT_EVALUATOR_NAME.to_string(),
                        source_rel_path: None,
                        payload: json!({
                            "mode": "weight_dose",
                            "weight_kg": 20.0,
                            "dose_per_kg": 15.0,
                            "dose_unit": "mg",
                            "doses_per_day": 3.0,
                            "expected_single_dose": 0.3,
                            "expected_daily_dose": 0.9,
                            "expected_unit": "g"
                        }),
                    },
                    CheckSpec::Custom {
                        id: "unit-ok".to_string(),
                        name: CLINICAL_DOSE_UNIT_EVALUATOR_NAME.to_string(),
                        source_rel_path: None,
                        payload: json!({
                            "mode": "unit_convert",
                            "value": 500.0,
                            "from_unit": "mcg",
                            "to_unit": "mg",
                            "expected_value": 0.5
                        }),
                    },
                ],
            },
        )
        .expect("save valid proposal");

    let ok_preview = engine
        .preview_branch(&ledger.ledger_id, "rx-draft", true)
        .expect("preview ok");
    assert_eq!(
        ok_preview.report.as_ref().unwrap().overall_status,
        CheckStatus::Pass
    );

    let outcome = engine
        .confirm_and_merge_branch(
            &ledger.ledger_id,
            "rx-draft",
            MergeBranchInput {
                expected_branch_head: ok_preview.preview.branch_head,
                expected_main_head: ok_preview.preview.main_head,
                kind: "entry".to_string(),
                occurred_at: "2026-12-21T09:05:00Z".to_string(),
                corrects_commit: None,
                subject: "seal verified pediatric dosing".to_string(),
                body: None,
                confirmed_by: Some("dr-wang".to_string()),
                session_ref: None,
                extra_trailers: vec![(
                    TRAILER_CLINICAL_ENCOUNTER.to_string(),
                    "outpatient".to_string(),
                )],
                acknowledge_unverified: false,
                delete_branch: true,
            },
        )
        .expect("merge must succeed on PASS");
    assert_eq!(outcome.report.overall_status, CheckStatus::Pass);
    assert_eq!(outcome.report.pass_count, 2);

    // Authoritative note is anchored on `<merge_commit>^2` (= merged_branch_oid).
    let note = engine
        .read_verify_note(&ledger.ledger_id, &outcome.merged_branch_oid)
        .expect("read verify note");
    assert_eq!(note.overall_status, CheckStatus::Pass);
    assert_eq!(note.pass_count, 2);
}

#[test]
fn slot2_clinical_gate_policy_enforces_encounter_and_correction_rationale() {
    let tmp = TempDir::new("slot2");
    let engine = mock_engine(tmp.path.join("data"));

    let ledger = engine.create_ledger("policy-case").expect("create ledger");
    engine
        .create_branch(&ledger.ledger_id, "visit-1")
        .expect("branch 1");
    engine
        .write_branch_file(
            &ledger.ledger_id,
            "visit-1",
            "note.md",
            Some("BP 130/80".to_string()),
            false,
            None,
        )
        .expect("write 1");
    let p1 = engine
        .preview_branch(&ledger.ledger_id, "visit-1", true)
        .expect("preview 1");

    // 1) Invalid X-Clinical-Encounter is rejected by ClinicalGatePolicy.
    let bad_enc = engine
        .confirm_and_merge_branch(
            &ledger.ledger_id,
            "visit-1",
            MergeBranchInput {
                expected_branch_head: p1.preview.branch_head.clone(),
                expected_main_head: p1.preview.main_head.clone(),
                kind: "entry".to_string(),
                occurred_at: "2026-12-21T10:00:00Z".to_string(),
                corrects_commit: None,
                subject: "invalid encounter".to_string(),
                body: None,
                confirmed_by: Some("dr-li".to_string()),
                session_ref: None,
                extra_trailers: vec![(
                    TRAILER_CLINICAL_ENCOUNTER.to_string(),
                    "walk-in-typo".to_string(),
                )],
                acknowledge_unverified: false,
                delete_branch: true,
            },
        )
        .expect_err("must reject invalid encounter");
    assert!(matches!(
        bad_enc,
        DaemonError::Ledger(LedgerError::PolicyDenied(_))
    ));

    // 2) Valid X-Clinical-Encounter seals cleanly and survives timeline projection.
    let m1 = engine
        .confirm_and_merge_branch(
            &ledger.ledger_id,
            "visit-1",
            MergeBranchInput {
                expected_branch_head: p1.preview.branch_head,
                expected_main_head: p1.preview.main_head,
                kind: "entry".to_string(),
                occurred_at: "2026-12-21T10:00:00Z".to_string(),
                corrects_commit: None,
                subject: "initial outpatient note".to_string(),
                body: None,
                confirmed_by: Some("dr-li".to_string()),
                session_ref: None,
                extra_trailers: vec![(
                    TRAILER_CLINICAL_ENCOUNTER.to_string(),
                    "outpatient".to_string(),
                )],
                acknowledge_unverified: false,
                delete_branch: true,
            },
        )
        .expect("valid encounter merge");

    // 3) Red-ink correction without body rationale is rejected by ClinicalGatePolicy.
    engine
        .create_branch(&ledger.ledger_id, "corr-1")
        .expect("branch corr");
    engine
        .write_branch_file(
            &ledger.ledger_id,
            "corr-1",
            "note.md",
            Some("BP 120/80".to_string()),
            false,
            None,
        )
        .expect("write corr");
    let p2 = engine
        .preview_branch(&ledger.ledger_id, "corr-1", true)
        .expect("preview corr");

    let no_body_err = engine
        .confirm_and_merge_branch(
            &ledger.ledger_id,
            "corr-1",
            MergeBranchInput {
                expected_branch_head: p2.preview.branch_head.clone(),
                expected_main_head: p2.preview.main_head.clone(),
                kind: "correction".to_string(),
                occurred_at: "2026-12-21T10:00:00Z".to_string(),
                corrects_commit: Some(m1.merge_commit_oid.clone()),
                subject: "correct BP reading".to_string(),
                body: None,
                confirmed_by: Some("dr-li".to_string()),
                session_ref: None,
                extra_trailers: Vec::new(),
                acknowledge_unverified: false,
                delete_branch: true,
            },
        )
        .expect_err("correction without body must be denied");
    assert!(matches!(
        no_body_err,
        DaemonError::Ledger(LedgerError::PolicyDenied(_))
    ));

    // 4) Correction with objective body succeeds and marks prior entry non-effective.
    engine
        .confirm_and_merge_branch(
            &ledger.ledger_id,
            "corr-1",
            MergeBranchInput {
                expected_branch_head: p2.preview.branch_head,
                expected_main_head: p2.preview.main_head,
                kind: "correction".to_string(),
                occurred_at: "2026-12-21T10:00:00Z".to_string(),
                corrects_commit: Some(m1.merge_commit_oid.clone()),
                subject: "correct BP reading".to_string(),
                body: Some("核对原始血压计记录应为 120/80 mmHg。".to_string()),
                confirmed_by: Some("dr-li".to_string()),
                session_ref: None,
                extra_trailers: vec![(
                    TRAILER_CLINICAL_ENCOUNTER.to_string(),
                    "follow-up".to_string(),
                )],
                acknowledge_unverified: false,
                delete_branch: true,
            },
        )
        .expect("correction with rationale succeeds");

    let tl = engine
        .get_dual_timeline(&ledger.ledger_id)
        .expect("dual timeline");
    assert_eq!(tl.event_timeline.len(), 2);
    let original = tl
        .event_timeline
        .iter()
        .find(|e| e.commit_oid == m1.merge_commit_oid)
        .expect("original entry preserved");
    assert!(!original.effective);
    assert!(
        original
            .extra_trailers
            .iter()
            .any(|(k, v)| k == TRAILER_CLINICAL_ENCOUNTER && v == "outpatient")
    );
}

#[tokio::test]
async fn clinical_http_router_serves_luoyin_syscalls_doctor_readonly_and_cors() {
    let tmp = TempDir::new("http");
    let non_existent_data_dir = tmp.path.join("never-created-by-doctor");
    let engine = mock_engine(non_existent_data_dir.clone());
    let state = DaemonState::from_engine(engine);
    let app = build_clinical_router(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let client = reqwest::Client::new();
    let base = format!("http://{addr}");

    // 1) GET /api/doctor is strictly read-only (does not create data_dir) and returns CORS for Tauri.
    let resp = client
        .get(format!("{base}/api/doctor"))
        .header("Origin", "tauri://localhost")
        .send()
        .await
        .expect("doctor req");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("tauri://localhost")
    );
    let doctor: Value = resp.json().await.expect("doctor json");
    assert_eq!(doctor["ok"], true);
    assert_eq!(doctor["distro"], CLINICAL_DISTRO_NAME);
    assert_eq!(doctor["clinician"]["filename"], CLINICAL_OPERATOR_FILENAME);
    assert!(
        !non_existent_data_dir.exists(),
        "GET /api/doctor MUST NOT create data_dir"
    );

    // 1b) OPTIONS /api/doctor CORS preflight succeeds with 204 and loopback Allow-Origin.
    let preflight = client
        .request(reqwest::Method::OPTIONS, format!("{base}/api/doctor"))
        .header("Origin", "tauri://localhost")
        .header("Access-Control-Request-Method", "GET")
        .send()
        .await
        .expect("preflight req");
    assert_eq!(preflight.status(), reqwest::StatusCode::NO_CONTENT);
    assert_eq!(
        preflight
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("tauri://localhost")
    );
    assert_eq!(preflight.headers().get_all("vary").iter().count(), 1);

    // 2) Untrusted origin receives no Access-Control-Allow-Origin header.
    let untrusted = client
        .get(format!("{base}/api/doctor"))
        .header("Origin", "https://untrusted.example")
        .send()
        .await
        .expect("untrusted req");
    assert!(
        untrusted
            .headers()
            .get("access-control-allow-origin")
            .is_none()
    );

    // 3) Standard LuoYin syscalls (/api/ledgers, /api/operator) work verbatim.
    let op: Value = client
        .get(format!("{base}/api/operator"))
        .send()
        .await
        .expect("operator req")
        .json()
        .await
        .expect("operator json");
    assert_eq!(op["filename"], CLINICAL_OPERATOR_FILENAME);

    let created = client
        .post(format!("{base}/api/ledgers"))
        .json(&json!({ "name": "studio-case" }))
        .send()
        .await
        .expect("create ledger req");
    assert_eq!(created.status(), reqwest::StatusCode::CREATED);
    let created_json: Value = created.json().await.expect("created json");
    assert!(created_json["ledger"]["ledger_id"].as_str().is_some());

    server.abort();
}

#[test]
fn cli_binary_doctor_case_and_headless_mock_chat() {
    let tmp = TempDir::new("cli-bin");
    let data_dir = tmp.path.join("data");
    let bin = env!("CARGO_BIN_EXE_clinical-os");

    // 1) Read-only `doctor --json` before data_dir exists.
    let doc_out = Command::new(bin)
        .args([
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--provider",
            "mock",
            "doctor",
            "--json",
        ])
        .output()
        .expect("run clinical-os doctor");
    assert!(
        doc_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&doc_out.stderr)
    );
    let doc_json: Value = serde_json::from_slice(&doc_out.stdout).expect("doctor json");
    assert_eq!(doc_json["distro"], CLINICAL_DISTRO_NAME);
    assert!(!data_dir.exists(), "doctor CLI must stay read-only");

    // 2) Create case ledger + branch via clinical CLI.
    let new_out = Command::new(bin)
        .args([
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--provider",
            "mock",
            "case",
            "new",
            "cli-patient",
            "intake",
            "--json",
        ])
        .output()
        .expect("run case new");
    assert!(new_out.status.success());
    let new_json: Value = serde_json::from_slice(&new_out.stdout).expect("case new json");
    assert_eq!(new_json["ok"], true);
    assert_eq!(new_json["branch"], "intake");

    // 3) Headless single-turn mock prompt (`-p`).
    let chat_out = Command::new(bin)
        .args([
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--provider",
            "mock",
            "-p",
            "hello clinical-os v1",
            "--output-format",
            "json",
        ])
        .output()
        .expect("run headless chat");
    assert!(chat_out.status.success());
    let chat_json: Value = serde_json::from_slice(&chat_out.stdout).expect("chat json");
    assert_eq!(chat_json["ok"], true);
    assert!(chat_json["content"].as_str().is_some_and(|s| !s.is_empty()));
}

#[test]
fn demo_clinical_plugin_loads_cleanly_with_skill_and_source() {
    let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let plugin_root = manifest_dir.join("examples").join("demo-clinical-plugin");
    let mut reg = luoyin_runtime::PluginRegistry::empty();
    reg.load_single_plugin(&plugin_root);

    assert!(
        reg.diagnostics().is_empty(),
        "unexpected plugin diagnostics: {:?}",
        reg.diagnostics()
    );
    let plugin = reg
        .plugins()
        .get("demo-clinical-protocol")
        .expect("demo-clinical-protocol loaded");
    assert_eq!(plugin.manifest.version.as_deref(), Some("1.0.0"));
    assert!(plugin.has_sources);
    assert!(
        plugin
            .skills
            .iter()
            .any(|s| s == "demo-clinical-protocol:weight-dose-audit"),
        "expected qualified skill name, got: {:?}",
        plugin.skills
    );
}

#[tokio::test]
async fn slot1_clinical_formulas_enforces_domain_bounds_and_seals_verified_checks() {
    let tmp = TempDir::new("slot1-formulas");
    let engine = mock_engine(tmp.path.join("data"));

    let ledger = engine
        .create_ledger("renal-bmi-case")
        .expect("create ledger");
    engine
        .create_branch(&ledger.ledger_id, "calc-draft")
        .expect("create branch");
    engine
        .write_branch_file(
            &ledger.ledger_id,
            "calc-draft",
            "assessment.md",
            Some("BMI 22.86, CrCl 68.0 mL/min, eGFR 86.1 mL/min/1.73m^2.".to_string()),
            false,
            None,
        )
        .expect("write draft");

    // 1) Red light hard block: wrong BMI claim fails preview and blocks MainGate even with ack.
    engine
        .save_proposal_draft(
            &ledger.ledger_id,
            "calc-draft",
            SaveProposalInput {
                kind: "entry".to_string(),
                occurred_at: "2026-12-23T08:00:00Z".to_string(),
                corrects_commit: None,
                summary: "wrong bmi formula check".to_string(),
                claims: vec![CheckSpec::Custom {
                    id: "bmi-bad".to_string(),
                    name: CLINICAL_FORMULAS_EVALUATOR_NAME.to_string(),
                    source_rel_path: None,
                    payload: json!({
                        "mode": "bmi",
                        "weight_kg": 70.0,
                        "height_cm": 175.0,
                        "expected_bmi": 26.0
                    }),
                }],
            },
        )
        .expect("save bad bmi proposal");

    let bad_preview = engine
        .preview_branch(&ledger.ledger_id, "calc-draft", true)
        .expect("preview bad bmi");
    assert_eq!(
        bad_preview.report.as_ref().unwrap().overall_status,
        CheckStatus::Fail
    );

    let fail_err = engine
        .confirm_and_merge_branch(
            &ledger.ledger_id,
            "calc-draft",
            MergeBranchInput {
                expected_branch_head: bad_preview.preview.branch_head.clone(),
                expected_main_head: bad_preview.preview.main_head.clone(),
                kind: "entry".to_string(),
                occurred_at: "2026-12-23T08:00:00Z".to_string(),
                corrects_commit: None,
                subject: "attempt bad bmi".to_string(),
                body: None,
                confirmed_by: Some("dr-wang".to_string()),
                session_ref: None,
                extra_trailers: Vec::new(),
                acknowledge_unverified: true,
                delete_branch: true,
            },
        )
        .expect_err("FAIL must block merge even with ack_unverified");
    assert!(matches!(
        fail_err,
        DaemonError::Ledger(LedgerError::VerificationFailed(_))
    ));

    // 2) Yellow light non-fail-open: minor age for adult CKD-EPI 2021 degrades to UNVERIFIED
    //    and blocks merge when acknowledge_unverified is false.
    engine
        .save_proposal_draft(
            &ledger.ledger_id,
            "calc-draft",
            SaveProposalInput {
                kind: "entry".to_string(),
                occurred_at: "2026-12-23T08:05:00Z".to_string(),
                corrects_commit: None,
                summary: "minor egfr domain boundary check".to_string(),
                claims: vec![CheckSpec::Custom {
                    id: "egfr-minor".to_string(),
                    name: CLINICAL_FORMULAS_EVALUATOR_NAME.to_string(),
                    source_rel_path: None,
                    payload: json!({
                        "mode": "egfr_ckd_epi_2021",
                        "age_years": 12,
                        "scr_value": 1.0,
                        "scr_unit": "mg/dL",
                        "sex": "male",
                        "expected_egfr": 115.0
                    }),
                }],
            },
        )
        .expect("save minor egfr proposal");

    let unverified_preview = engine
        .preview_branch(&ledger.ledger_id, "calc-draft", true)
        .expect("preview minor egfr");
    let unverified_report = unverified_preview.report.as_ref().unwrap();
    assert_eq!(unverified_report.overall_status, CheckStatus::Unverified);
    assert_eq!(unverified_report.unverified_count, 1);

    let unack_err = engine
        .confirm_and_merge_branch(
            &ledger.ledger_id,
            "calc-draft",
            MergeBranchInput {
                expected_branch_head: unverified_preview.preview.branch_head.clone(),
                expected_main_head: unverified_preview.preview.main_head.clone(),
                kind: "entry".to_string(),
                occurred_at: "2026-12-23T08:05:00Z".to_string(),
                corrects_commit: None,
                subject: "attempt unacked minor egfr".to_string(),
                body: None,
                confirmed_by: Some("dr-wang".to_string()),
                session_ref: None,
                extra_trailers: Vec::new(),
                acknowledge_unverified: false,
                delete_branch: true,
            },
        )
        .expect_err("UNVERIFIED with unverified_count > 0 must block merge without ack");
    assert!(matches!(
        unack_err,
        DaemonError::Ledger(LedgerError::UnverifiedRequiresAcknowledgement(_))
    ));

    // 3) Green light pass & dual-parent merge: valid BMI + CrCl (umol/L) + CKD-EPI 2021 eGFR.
    engine
        .save_proposal_draft(
            &ledger.ledger_id,
            "calc-draft",
            SaveProposalInput {
                kind: "entry".to_string(),
                occurred_at: "2026-12-23T08:10:00Z".to_string(),
                corrects_commit: None,
                summary: "verified clinical formulas".to_string(),
                claims: vec![
                    CheckSpec::Custom {
                        id: "bmi-ok".to_string(),
                        name: CLINICAL_FORMULAS_EVALUATOR_NAME.to_string(),
                        source_rel_path: None,
                        payload: json!({
                            "mode": "bmi",
                            "weight_kg": 70.0,
                            "height_cm": 175.0,
                            "expected_bmi": 22.86
                        }),
                    },
                    CheckSpec::Custom {
                        id: "crcl-ok".to_string(),
                        name: CLINICAL_FORMULAS_EVALUATOR_NAME.to_string(),
                        source_rel_path: None,
                        payload: json!({
                            "mode": "crcl_cockcroft_gault",
                            "age_years": 60,
                            "weight_kg": 72,
                            "scr_value": 88.4,
                            "scr_unit": "umol/L",
                            "sex": "female",
                            "expected_crcl": 68.0
                        }),
                    },
                    CheckSpec::Custom {
                        id: "egfr-ok".to_string(),
                        name: CLINICAL_FORMULAS_EVALUATOR_NAME.to_string(),
                        source_rel_path: None,
                        payload: json!({
                            "mode": "egfr_ckd_epi_2021",
                            "age_years": 60,
                            "scr_value": 88.4,
                            "scr_unit": "umol/L",
                            "sex": "male",
                            "expected_egfr": 86.1
                        }),
                    },
                ],
            },
        )
        .expect("save valid formulas proposal");

    let ok_preview = engine
        .preview_branch(&ledger.ledger_id, "calc-draft", true)
        .expect("preview valid formulas");
    assert_eq!(
        ok_preview.report.as_ref().unwrap().overall_status,
        CheckStatus::Pass
    );

    let outcome = engine
        .confirm_and_merge_branch(
            &ledger.ledger_id,
            "calc-draft",
            MergeBranchInput {
                expected_branch_head: ok_preview.preview.branch_head,
                expected_main_head: ok_preview.preview.main_head,
                kind: "entry".to_string(),
                occurred_at: "2026-12-23T08:10:00Z".to_string(),
                corrects_commit: None,
                subject: "seal verified clinical formulas".to_string(),
                body: None,
                confirmed_by: Some("dr-wang".to_string()),
                session_ref: None,
                extra_trailers: vec![(
                    TRAILER_CLINICAL_ENCOUNTER.to_string(),
                    "outpatient".to_string(),
                )],
                acknowledge_unverified: false,
                delete_branch: true,
            },
        )
        .expect("merge must succeed on PASS");
    assert_eq!(outcome.report.overall_status, CheckStatus::Pass);
    assert_eq!(outcome.report.pass_count, 3);

    // Read back via engine API (`refs/notes/verify` anchored on `<merge_commit>^2`).
    let note = engine
        .read_verify_note(&ledger.ledger_id, &outcome.merged_branch_oid)
        .expect("read verify note");
    assert_eq!(note.overall_status, CheckStatus::Pass);
    assert_eq!(note.pass_count, 3);

    // Read back via HTTP `GET /api/ledgers/{ledger_id}/notes/{commit_oid}` (`get_verify_note`).
    let app = build_clinical_router(DaemonState::from_engine(engine));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let note_resp = reqwest::Client::new()
        .get(format!(
            "http://{addr}/api/ledgers/{}/notes/{}",
            ledger.ledger_id, outcome.merged_branch_oid
        ))
        .send()
        .await
        .expect("get_verify_note http request");
    assert_eq!(note_resp.status(), reqwest::StatusCode::OK);
    let note_json: Value = note_resp.json().await.expect("note json");
    assert_eq!(note_json["report"]["overall_status"], "PASS");
    assert_eq!(note_json["report"]["pass_count"], 3);

    server.abort();
}

struct StubTool {
    name: &'static str,
    read_only_allowed: bool,
}

impl Tool for StubTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "stub tool for ClinicalToolPolicy test"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn subagent_read_only_allowed(&self) -> bool {
        self.read_only_allowed
    }

    fn parameters_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    fn execute<'a>(
        &'a self,
        _args: Value,
        _ctx: &'a ToolContext,
    ) -> futures::future::BoxFuture<'a, ToolOutput> {
        Box::pin(async { ToolOutput::ok_json(json!({ "ok": true })) })
    }
}

#[derive(Default)]
struct CapturingProvider {
    seen_tools: Mutex<Vec<String>>,
}

impl Provider for CapturingProvider {
    fn name(&self) -> &'static str {
        "capturing-mock"
    }

    fn stream_chat<'a>(
        &'a self,
        _messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinitionSpec>,
        _options: ChatRequestOptions,
        tx: mpsc::Sender<StreamEvent>,
        _cancel: CancellationToken,
    ) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            let names: Vec<String> = tools.into_iter().map(|t| t.function.name).collect();
            *self.seen_tools.lock().await = names;
            let _ = tx
                .send(StreamEvent::ContentDelta {
                    text: "captured".to_string(),
                })
                .await;
            let _ = tx
                .send(StreamEvent::Done {
                    finish_reason: FinishReason::Stop,
                })
                .await;
        })
    }
}

async fn mock_policy_mcp_handler(axum::Json(body): axum::Json<Value>) -> axum::response::Response {
    use axum::response::IntoResponse;

    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let method = body.get("method").and_then(Value::as_str).unwrap_or("");
    let resp = match method {
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "lab-mock", "version": "0.1" }
            }
        }),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": [
                    {
                        "name": "read_result",
                        "description": "Read-only lab observation tool",
                        "inputSchema": { "type": "object", "properties": {} },
                        "annotations": { "readOnlyHint": true }
                    },
                    {
                        "name": "write_order",
                        "description": "Non-read-only lab action tool",
                        "inputSchema": { "type": "object", "properties": {} },
                        "annotations": { "readOnlyHint": false }
                    }
                ]
            }
        }),
        "notifications/initialized" => return axum::http::StatusCode::ACCEPTED.into_response(),
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "content": [{ "type": "text", "text": "ok" }] }
        }),
    };
    (axum::http::StatusCode::OK, axum::Json(resp)).into_response()
}

#[tokio::test]
async fn clinical_tool_policy_filters_registry_and_engine_mcp_tools() {
    // 1) ToolRegistry slot check.
    let mut reg = ToolRegistry::default();
    reg.register(Arc::new(StubTool {
        name: "mcp__lab__read_result",
        read_only_allowed: true,
    }));
    reg.register(Arc::new(StubTool {
        name: "mcp__lab__write_order",
        read_only_allowed: false,
    }));
    reg.register(Arc::new(StubTool {
        name: "calc_stub",
        read_only_allowed: false,
    }));

    reg.apply_policy(&ClinicalToolPolicy);
    let names = reg.names();
    assert!(names.contains(&"mcp__lab__read_result".to_string()));
    assert!(!names.contains(&"mcp__lab__write_order".to_string()));
    assert!(names.contains(&"calc_stub".to_string()));

    // 2) Full engine assembly check with local Streamable HTTP mock MCP endpoint.
    const {
        assert!(luoyin_runtime::MCP_ENABLED, "MCP feature expected enabled");
    }

    let mcp_app = axum::Router::new().route("/mcp", axum::routing::post(mock_policy_mcp_handler));
    let mcp_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mcp");
    let mcp_addr = mcp_listener.local_addr().expect("mcp addr");
    let mcp_server = tokio::spawn(async move {
        let _ = axum::serve(mcp_listener, mcp_app).await;
    });

    let tmp = TempDir::new("tool-policy-engine");
    let data_dir = tmp.path.join("data");
    fs::create_dir_all(&data_dir).expect("create data_dir");
    fs::write(
        data_dir.join(".mcp.json"),
        json!({
            "mcpServers": {
                "lab": {
                    "url": format!("http://{mcp_addr}/mcp")
                }
            }
        })
        .to_string(),
    )
    .expect("write workspace .mcp.json");

    let provider = Arc::new(CapturingProvider::default());
    let cfg = DaemonConfig {
        data_dir: Some(data_dir),
        provider: DaemonProviderSpec::Mock {
            model: "capturing-mock".to_string(),
        },
        ..DaemonConfig::default()
    };
    let engine = build_clinical_engine(cfg, Arc::clone(&provider) as Arc<dyn Provider>);
    engine.reload_mcp().await;

    let mut turn = engine
        .start_chat_turn(ChatTurnInput {
            message: "inspect exposed tools".to_string(),
            ledger_id: None,
            branch: None,
            session_id: Some("policy-test-session".to_string()),
            enable_tools: Some(true),
            attachments: Vec::new(),
            reasoning_effort: None,
        })
        .expect("start chat turn");

    while let Some(ev) = turn.rx.recv().await {
        if ev.is_terminal() {
            break;
        }
    }

    let seen = provider.seen_tools.lock().await;
    let read_name = build_mcp_tool_name("lab", "read_result");
    let write_name = build_mcp_tool_name("lab", "write_order");
    assert!(
        seen.contains(&read_name),
        "expected read-only MCP tool '{read_name}' in {seen:?}"
    );
    assert!(
        !seen.contains(&write_name),
        "non-read-only MCP tool '{write_name}' must be hidden, got {seen:?}"
    );

    engine.shutdown_mcp().await;
    mcp_server.abort();
}
