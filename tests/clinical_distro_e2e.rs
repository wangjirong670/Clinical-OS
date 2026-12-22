use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use clinical_os::distro::{
    CLINICAL_DISTRO_NAME, CLINICAL_DOSE_UNIT_EVALUATOR_NAME, CLINICAL_OPERATOR_FILENAME,
    TRAILER_CLINICAL_ENCOUNTER, build_clinical_engine, build_clinical_router,
};
use luoyin_daemon::{
    DaemonConfig, DaemonError, DaemonProviderSpec, DaemonState, EchoMockProvider, MergeBranchInput,
    SaveProposalInput,
};
use luoyin_ledger::{CheckSpec, CheckStatus, LedgerError};
use serde_json::{Value, json};
use tokio::net::TcpListener;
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

    let ledger = engine.create_ledger("peds-dose-case").expect("create ledger");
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
    assert!(original
        .extra_trailers
        .iter()
        .any(|(k, v)| k == TRAILER_CLINICAL_ENCOUNTER && v == "outpatient"));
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
    assert!(untrusted.headers().get("access-control-allow-origin").is_none());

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
