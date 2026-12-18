use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use clinical_os::ledger::{
    CaseRepo, ClinicalKind, ConfirmMergeRequest, UnverifiedFallbackEvaluator,
};
use serde_json::Value;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "clinical_os_timeline_{tag}_{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct SeededTimeline {
    visit_oid: String,
    correction_oid: String,
    draft_commit_oid: String,
}

fn seed_visit_correction_and_draft(repo: &CaseRepo) -> SeededTimeline {
    let main0 = repo.main_head_oid().unwrap();
    let gate = repo.main_gate();

    let visit_branch = repo.create_branch("visit-timeline", main0).unwrap();
    let visit_head = visit_branch
        .write_file(main0, "chart.md", "初诊：记录甲。\n", "draft visit note")
        .unwrap();
    let mut visit_req = ConfirmMergeRequest::new(
        "visit-timeline",
        visit_head,
        main0,
        ClinicalKind::Visit,
        "2026-12-16",
        "timeline-doctor",
        "sess-visit",
        "初诊记录",
    );
    visit_req.acknowledge_unverified = true;
    let visit_outcome = gate
        .confirm_and_merge(visit_req, &UnverifiedFallbackEvaluator, None)
        .unwrap();
    let visit_oid: gix::ObjectId = visit_outcome.merge_commit_oid.parse().unwrap();

    let correction_branch = repo
        .create_branch("correction-timeline", visit_oid)
        .unwrap();
    let correction_head = correction_branch
        .write_file(
            visit_oid,
            "chart.md",
            "更正：记录乙。\n",
            "draft correction note",
        )
        .unwrap();
    let mut correction_req = ConfirmMergeRequest::new(
        "correction-timeline",
        correction_head,
        visit_oid,
        ClinicalKind::Correction,
        "2026-12-16T09:00:00+08:00",
        "timeline-doctor",
        "sess-correction",
        "红字冲正：更正记录甲",
    );
    correction_req.corrects_commit = Some(visit_outcome.merge_commit_oid.clone());
    correction_req.acknowledge_unverified = true;
    let correction_outcome = gate
        .confirm_and_merge(correction_req, &UnverifiedFallbackEvaluator, None)
        .unwrap();
    let correction_oid: gix::ObjectId = correction_outcome.merge_commit_oid.parse().unwrap();

    let draft_branch = repo
        .create_branch("draft-timeline-open", correction_oid)
        .unwrap();
    let draft_commit_oid = draft_branch
        .write_file(
            correction_oid,
            "draft-only.md",
            "DRAFT-NOT-POSTED\n",
            "未过账草稿不应出现在时间线",
        )
        .unwrap();

    SeededTimeline {
        visit_oid: visit_outcome.merge_commit_oid,
        correction_oid: correction_outcome.merge_commit_oid,
        draft_commit_oid: draft_commit_oid.to_string(),
    }
}

#[test]
fn case_repo_timeline_marks_corrected_visit_and_excludes_working_draft() {
    let tmp = TempDir::new("repo");
    let repo = CaseRepo::init(tmp.path().join("case")).unwrap();
    let seeded = seed_visit_correction_and_draft(&repo);

    let timeline = repo.timeline().unwrap();
    assert_eq!(timeline.len(), 2);
    assert_eq!(timeline[0].commit_oid, seeded.visit_oid);
    assert_eq!(timeline[0].subject, "初诊记录");
    assert_eq!(timeline[0].kind, ClinicalKind::Visit);
    assert_eq!(timeline[0].occurred_at, "2026-12-16");
    assert!(!timeline[0].effective);
    assert_eq!(
        timeline[0].corrected_by,
        vec![seeded.correction_oid.clone()]
    );
    assert_eq!(timeline[0].corrects_commit, None);

    assert_eq!(timeline[1].commit_oid, seeded.correction_oid);
    assert_eq!(timeline[1].subject, "红字冲正：更正记录甲");
    assert_eq!(timeline[1].kind, ClinicalKind::Correction);
    assert_eq!(timeline[1].occurred_at, "2026-12-16T09:00:00+08:00");
    assert!(timeline[1].effective);
    assert!(timeline[1].corrected_by.is_empty());
    assert_eq!(
        timeline[1].corrects_commit.as_deref(),
        Some(seeded.visit_oid.as_str())
    );

    assert!(timeline
        .iter()
        .all(|entry| entry.commit_oid != seeded.draft_commit_oid));
    assert!(repo.branch_handle("draft-timeline-open").is_ok());
    assert_eq!(
        repo.main_head_oid().unwrap().to_string(),
        seeded.correction_oid
    );
}

fn run_cli(data_dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_clinical-os"))
        .arg("--data-dir")
        .arg(data_dir)
        .args(args)
        .output()
        .expect("run clinical-os")
}

#[test]
fn cli_timeline_case_json_and_human_output_share_the_read_only_projection() {
    let tmp = TempDir::new("cli");
    let data_dir = tmp.path().join("data");
    let created = run_cli(&data_dir, &["case", "create", "时间线 CLI 病例", "--json"]);
    assert!(
        created.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let created_json: Value = serde_json::from_slice(&created.stdout).unwrap();
    let case_id = created_json["case"]["case_id"]
        .as_str()
        .unwrap()
        .to_string();
    let case_repo_path = fs::read_dir(data_dir.join("cases"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.join(".git").exists())
        .unwrap();
    let repo = CaseRepo::open(case_repo_path).unwrap();
    let seeded = seed_visit_correction_and_draft(&repo);

    let json_out = run_cli(&data_dir, &["timeline", "--case", &case_id, "--json"]);
    assert!(
        json_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let json: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(json["ok"], true);
    let timeline = json["timeline"].as_array().unwrap();
    assert_eq!(timeline.len(), 2);

    assert_eq!(timeline[0]["commit_oid"], seeded.visit_oid);
    assert_eq!(timeline[0]["subject"], "初诊记录");
    assert_eq!(timeline[0]["kind"], "visit");
    assert_eq!(timeline[0]["occurred_at"], "2026-12-16");
    assert_eq!(timeline[0]["effective"], false);
    assert_eq!(
        timeline[0]["corrected_by"],
        serde_json::json!([seeded.correction_oid.clone()])
    );
    assert_eq!(timeline[0]["corrects_commit"], Value::Null);

    assert_eq!(timeline[1]["commit_oid"], seeded.correction_oid);
    assert_eq!(timeline[1]["subject"], "红字冲正：更正记录甲");
    assert_eq!(timeline[1]["kind"], "correction");
    assert_eq!(timeline[1]["occurred_at"], "2026-12-16T09:00:00+08:00");
    assert_eq!(timeline[1]["effective"], true);
    assert_eq!(timeline[1]["corrected_by"], serde_json::json!([]));
    assert_eq!(timeline[1]["corrects_commit"], seeded.visit_oid);

    let draft_oid = serde_json::json!(seeded.draft_commit_oid.clone());
    assert!(timeline.iter().all(|entry| {
        entry["commit_oid"] != draft_oid && entry["subject"] != "未过账草稿不应出现在时间线"
    }));

    let short_id: String = case_id.chars().take(8).collect();
    let text_out = run_cli(&data_dir, &["timeline", "--case", &short_id]);
    assert!(
        text_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&text_out.stderr)
    );
    let text = String::from_utf8(text_out.stdout).unwrap();
    let current_pos = text.find("当前有效（1）").unwrap();
    let corrected_pos = text.find("已冲正（不生效）（1）").unwrap();
    let correction_pos = text.find("红字冲正：更正记录甲").unwrap();
    let corrected_visit_pos = text.find("初诊记录").unwrap();
    assert!(current_pos < correction_pos);
    assert!(correction_pos < corrected_pos);
    assert!(corrected_pos < corrected_visit_pos);
    assert!(text.contains("[当前有效]"));
    assert!(text.contains("[已冲正·不生效]"));
    assert!(text.contains(&format!("冲正目标: {}", &seeded.visit_oid[..8])));
    assert!(text.contains(&format!("被冲正记录: {}", &seeded.correction_oid[..8])));
    assert!(!text.contains("未过账草稿不应出现在时间线"));
    assert!(!text.contains("DRAFT-NOT-POSTED"));
}
