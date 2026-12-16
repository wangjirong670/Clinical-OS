use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("clinical-os-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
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

use clinical_os::ledger::{
    check_case_insensitive_collision, compute_file_sha256, inspect_stale_locks,
    parse_posting_trailers, validate_repo_relative_path, validate_working_branch_name,
    BranchFileOp, CaseRepo, CheckEvaluator, CheckKind, CheckResult, CheckSpec, CheckStatus,
    ClinicalKind, ConfirmMergeRequest, DiffChangeKind, LedgerError, MainMonotonicityStatus,
    UnverifiedFallbackEvaluator, CLINICAL_VERIFY_NOTES_REF,
};
use clinical_os::tools::calc::evaluate_calc_expression;
use clinical_os::tools::date_diff::evaluate_date_diff;

struct TestQuoteAndCalcEvaluator {
    source_root: Option<PathBuf>,
}

impl TestQuoteAndCalcEvaluator {
    fn none() -> Self {
        Self { source_root: None }
    }

    fn with_dir(dir: &Path) -> Self {
        Self {
            source_root: Some(dir.to_path_buf()),
        }
    }
}

impl CheckEvaluator for TestQuoteAndCalcEvaluator {
    fn evaluate(&self, spec: &CheckSpec) -> CheckResult {
        match spec {
            CheckSpec::VerifyQuote {
                id,
                rel_path,
                quote,
                expected_sha256,
            } => {
                let Some(root) = self.source_root.as_deref() else {
                    return CheckResult {
                        spec_id: id.clone(),
                        kind: CheckKind::VerifyQuote,
                        status: CheckStatus::Unverified,
                        source_rel_path: Some(rel_path.clone()),
                        source_sha256: None,
                        detail: "未提供 source_root".into(),
                        context_excerpt: None,
                    };
                };
                let full_path = root.join(rel_path);
                let Ok(bytes) = fs::read(&full_path) else {
                    return CheckResult {
                        spec_id: id.clone(),
                        kind: CheckKind::VerifyQuote,
                        status: CheckStatus::Unverified,
                        source_rel_path: Some(rel_path.clone()),
                        source_sha256: None,
                        detail: format!("源文件不存在: {rel_path}"),
                        context_excerpt: None,
                    };
                };
                let live_sha = compute_file_sha256(&full_path).unwrap();
                if let Some(exp) = expected_sha256 {
                    if exp != &live_sha {
                        return CheckResult {
                            spec_id: id.clone(),
                            kind: CheckKind::VerifyQuote,
                            status: CheckStatus::Unverified,
                            source_rel_path: Some(rel_path.clone()),
                            source_sha256: Some(live_sha),
                            detail: "预期 sha256 与实时文件不一致".into(),
                            context_excerpt: None,
                        };
                    }
                }
                let text = String::from_utf8_lossy(&bytes);
                let status = if text.contains(quote) {
                    CheckStatus::Pass
                } else {
                    CheckStatus::Fail
                };
                CheckResult {
                    spec_id: id.clone(),
                    kind: CheckKind::VerifyQuote,
                    status,
                    source_rel_path: Some(rel_path.clone()),
                    source_sha256: Some(live_sha),
                    detail: if status == CheckStatus::Pass {
                        "引文命中原文".into()
                    } else {
                        "引文未命中原文".into()
                    },
                    context_excerpt: Some(quote.clone()),
                }
            }
            CheckSpec::Calc {
                id,
                expression,
                expected_result,
                precision,
            } => {
                let (status, detail) = match evaluate_calc_expression(expression, *precision) {
                    Ok(eval) => {
                        let ok = expected_result.as_deref().map_or(true, |exp| {
                            exp.trim().parse::<f64>().map_or(eval.formatted == exp.trim(), |v| {
                                (eval.value - v).abs() < 1e-9
                            })
                        });
                        let status = if ok { CheckStatus::Pass } else { CheckStatus::Fail };
                        (status, format!("{} = {}", eval.expression, eval.formatted))
                    }
                    Err(err) => (CheckStatus::Fail, format!("算式 '{expression}' 无法求值: {err}")),
                };
                CheckResult {
                    spec_id: id.clone(),
                    kind: CheckKind::Calc,
                    status,
                    source_rel_path: None,
                    source_sha256: None,
                    detail,
                    context_excerpt: None,
                }
            }
            CheckSpec::DateDiff {
                id,
                occurred_at,
                reference_date,
                window_days,
                window_range,
            } => {
                let (status, detail) = match evaluate_date_diff(
                    occurred_at,
                    Some(reference_date.as_str()),
                    *window_days,
                    window_range.map(|(a, b)| [a, b]),
                ) {
                    Ok(eval) => (
                        CheckStatus::Pass,
                        format!(
                            "{} -> {} : {}",
                            eval.occurred_date, eval.reference_date, eval.status_label
                        ),
                    ),
                    Err(err) => (CheckStatus::Fail, format!("日期差计算失败: {err}")),
                };
                CheckResult {
                    spec_id: id.clone(),
                    kind: CheckKind::DateDiff,
                    status,
                    source_rel_path: None,
                    source_sha256: None,
                    detail,
                    context_excerpt: None,
                }
            }
            CheckSpec::Custom {
                id,
                source_rel_path,
                payload,
                ..
            } => CheckResult {
                spec_id: id.clone(),
                kind: CheckKind::Custom,
                status: if payload.get("force_fail").and_then(|v| v.as_bool()) == Some(true) {
                    CheckStatus::Fail
                } else {
                    CheckStatus::Pass
                },
                source_rel_path: source_rel_path.clone(),
                source_sha256: None,
                detail: "自定义校验".into(),
                context_excerpt: None,
            },
        }
    }
}

fn set_claims(repo: &CaseRepo, branch: &str, claims: Vec<CheckSpec>) {
    let handle = repo.branch_handle(branch).expect("branch exists");
    let head = handle.head_oid().expect("branch head").to_string();
    handle
        .save_merge_proposal_draft(
            ClinicalKind::Visit,
            "2026-12-15T00:00:00Z",
            None,
            "test claims snapshot",
            head,
            claims,
        )
        .unwrap();
}

fn count_git_object_files(git_dir: &Path) -> usize {
    let objects_dir = git_dir.join("objects");
    let mut count = 0usize;
    if let Ok(entries) = fs::read_dir(&objects_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name.len() == 2 && name.chars().all(|c| c.is_ascii_hexdigit()) {
                    if let Ok(sub) = fs::read_dir(&path) {
                        count += sub.flatten().filter(|e| e.path().is_file()).count();
                    }
                } else if name == "pack" {
                    if let Ok(sub) = fs::read_dir(&path) {
                        count += sub.flatten().filter(|e| e.path().is_file()).count();
                    }
                }
            }
        }
    }
    count
}

#[test]
fn init_isolated_default_branch_main_lock_timeout_and_stable_case_id_across_move() {
    let tmp = TempDir::new();
    let repo_path = tmp.path().join("case-001");
    let case_repo = CaseRepo::init(&repo_path).unwrap();
    let original_case_id = case_repo.case_id();

    // Verify HEAD points to refs/heads/main and worktree remains 100% pure (only .git exists).
    let raw_head = fs::read_to_string(repo_path.join(".git").join("HEAD")).unwrap();
    assert_eq!(raw_head.trim(), "ref: refs/heads/main");
    let worktree_entries: Vec<String> = fs::read_dir(&repo_path)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(worktree_entries, vec![".git"]);

    // Verify isolated options override core.filesRefLockTimeout=2000.
    let gix_repo = gix::ThreadSafeRepository::open_opts(
        &repo_path,
        clinical_os::ledger::isolated_open_options(),
    )
    .unwrap()
    .to_thread_local();
    assert_eq!(
        gix_repo.config_snapshot().integer("core.filesRefLockTimeout"),
        Some(2000)
    );

    // Move/rename entire repository directory -> CaseId persists and remains identical.
    let moved_path = tmp.path().join("moved-病例仓-001");
    fs::rename(&repo_path, &moved_path).unwrap();
    let reopened = CaseRepo::open(&moved_path).unwrap();
    assert_eq!(reopened.case_id(), original_case_id);
}

#[test]
fn branch_lifecycle_create_must_not_exist_and_branch_handle_isolates_main() {
    let tmp = TempDir::new();
    let repo = CaseRepo::init(tmp.path().join("case")).unwrap();
    let main_oid = repo.main_head_oid().unwrap();

    // Reject main / HEAD / illegal names in create_branch and BranchHandle::open.
    for illegal in ["main", "refs/heads/main", "HEAD", "head", "../escape", "bad..name", "bad branch", ""] {
        assert!(
            matches!(
                repo.create_branch(illegal, main_oid),
                Err(LedgerError::ProtectedMainBranch(_)) | Err(LedgerError::InvalidRefName(_))
            ),
            "expected rejection for branch '{illegal}'"
        );
        assert!(
            matches!(
                repo.branch_handle(illegal),
                Err(LedgerError::ProtectedMainBranch(_)) | Err(LedgerError::InvalidRefName(_))
            ),
            "expected BranchHandle rejection for '{illegal}'"
        );
    }

    // Create valid branch with MustNotExist; duplicate creation must fail with BranchAlreadyExists.
    let handle = repo.create_branch("visit-2026-12-15", main_oid).unwrap();
    assert_eq!(handle.branch_name(), "visit-2026-12-15");
    assert_eq!(handle.full_ref_name().as_bstr(), "refs/heads/visit-2026-12-15");

    let dup = repo.create_branch("visit-2026-12-15", main_oid);
    assert!(matches!(dup, Err(LedgerError::BranchAlreadyExists(_))));

    // BranchHandle pure ODB writes & proposal drafts never mutate main and keep tree pure.
    let tip1 = handle
        .write_file(main_oid, "notes/初诊记录.md", "主诉：颈痛伴右上肢麻木\n", "初诊记录")
        .unwrap();
    assert_ne!(tip1, main_oid);
    assert_eq!(repo.main_head_oid().unwrap(), main_oid);

    let draft = handle
        .save_merge_proposal_draft(
            ClinicalKind::Visit,
            "2026-12-15T09:30:00Z",
            None,
            "初诊拟诊神经根型颈椎病",
            tip1.to_string(),
            Vec::new(),
        )
        .unwrap();
    assert_eq!(handle.load_merge_proposal_draft().unwrap(), Some(draft.clone()));
    assert_eq!(draft.declared_at_head, tip1.to_string());
    assert!(draft.claims.is_empty());

    // Business file tree must NOT contain any sidecar metadata files.
    let files = handle.list_files().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "notes/初诊记录.md");

    // Stale expected_branch_oid fails with ReferenceOutOfDate (CAS protection).
    let stale_write = handle.write_file(main_oid, "notes/stale.md", "bad", "stale");
    assert!(matches!(stale_write, Err(LedgerError::ReferenceOutOfDate { .. })));

    // Multi-op commit including delete + upsert via BranchFileOp works cleanly.
    let tip2 = handle
        .commit_changes(
            tip1,
            &[
                BranchFileOp::Upsert {
                    path: "notes/复诊.md".into(),
                    content: b"updated".to_vec(),
                },
                BranchFileOp::Delete {
                    path: "notes/初诊记录.md".into(),
                },
            ],
            "replace note",
        )
        .unwrap();
    let files_after_del = handle.list_files().unwrap();
    assert_eq!(files_after_del.len(), 1);
    assert_eq!(files_after_del[0].path, "notes/复诊.md");
    assert_ne!(tip2, tip1);

    // Type-level check: BranchHandle has no method or constructor targeting main.
    assert!(validate_working_branch_name("main").is_err());
    assert!(validate_working_branch_name("HEAD").is_err());
    assert!(validate_repo_relative_path("../secret").is_err());
    assert!(validate_repo_relative_path(".git/config").is_err());
}

#[test]
fn concurrent_cas_conflict_on_main_reports_reference_out_of_date_with_zero_lost_commits() {
    let tmp = TempDir::new();
    let repo = CaseRepo::init(tmp.path().join("case")).unwrap();
    let base_main = repo.main_head_oid().unwrap();

    let b1 = repo.create_branch("branch-a", base_main).unwrap();
    let b1_head = b1
        .write_file(base_main, "a.md", "记录 A\n", "add a")
        .unwrap();

    let b2 = repo.create_branch("branch-b", base_main).unwrap();
    let b2_head = b2
        .write_file(base_main, "b.md", "记录 B\n", "add b")
        .unwrap();

    // Verify both branches have PASS reports so both reach the CAS ref update step.
    let gate = repo.main_gate();
    let eval = TestQuoteAndCalcEvaluator::none();
    let calc_spec = vec![CheckSpec::Calc {
        id: "c1".into(),
        expression: "(3+4+2+2+1+3 - (2+2+1+1+1+2)) / (17 - 9) * 100".into(),
        expected_result: Some("75.0".into()),
        precision: Some(1),
    }];
    set_claims(&repo, "branch-a", calc_spec.clone());
    set_claims(&repo, "branch-b", calc_spec);
    gate.run_verification("branch-a", b1_head, &eval, None)
        .unwrap();
    gate.run_verification("branch-b", b2_head, &eval, None)
        .unwrap();

    let barrier = Arc::new(Barrier::new(2));
    let gate_a = gate.clone();
    let gate_b = gate.clone();
    let bar_a = Arc::clone(&barrier);
    let bar_b = Arc::clone(&barrier);

    let t1 = std::thread::spawn(move || {
        let req = ConfirmMergeRequest::new(
            "branch-a",
            b1_head,
            base_main,
            ClinicalKind::Visit,
            "2026-12-15",
            "doctor-1",
            "sess-a",
            "Merge branch A",
        );
        bar_a.wait();
        gate_a.confirm_and_merge(req, &TestQuoteAndCalcEvaluator::none(), None)
    });

    let t2 = std::thread::spawn(move || {
        let req = ConfirmMergeRequest::new(
            "branch-b",
            b2_head,
            base_main,
            ClinicalKind::Visit,
            "2026-12-15",
            "doctor-2",
            "sess-b",
            "Merge branch B",
        );
        bar_b.wait();
        gate_b.confirm_and_merge(req, &TestQuoteAndCalcEvaluator::none(), None)
    });

    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();

    // Exactly one succeeds and the loser fails with MainHeadDrifted or ReferenceOutOfDate.
    let (winner_outcome, loser_err) = match (r1, r2) {
        (Ok(ok), Err(err)) | (Err(err), Ok(ok)) => (ok, err),
        (Ok(_), Ok(_)) => panic!("both concurrent merges against same base_main cannot succeed"),
        (Err(e1), Err(e2)) => panic!("one concurrent merge must succeed: e1={e1}, e2={e2}"),
    };
    assert!(
        matches!(
            loser_err,
            LedgerError::ReferenceOutOfDate { .. } | LedgerError::MainHeadDrifted { .. }
        ),
        "unexpected loser error: {loser_err}"
    );

    // Refresh main_head and merge the remaining branch sequentially -> zero lost commits!
    let winner_oid: gix::ObjectId = winner_outcome.merge_commit_oid.parse().unwrap();
    assert_eq!(repo.main_head_oid().unwrap(), winner_oid);

    let remaining_branch = if winner_outcome.merged_branch_oid == b1_head.to_string() {
        ("branch-b", b2_head)
    } else {
        ("branch-a", b1_head)
    };
    let req_second = ConfirmMergeRequest::new(
        remaining_branch.0,
        remaining_branch.1,
        winner_oid,
        ClinicalKind::Visit,
        "2026-12-15",
        "doctor-retry",
        "sess-retry",
        "Merge remaining branch after refresh",
    );
    gate.confirm_and_merge(req_second, &eval, None).unwrap();

    let main_files: Vec<String> = repo
        .list_main_files()
        .unwrap()
        .into_iter()
        .map(|f| f.path)
        .collect();
    assert_eq!(main_files, vec!["a.md".to_string(), "b.md".to_string()]);
}

#[test]
fn preview_merge_writes_zero_disk_objects_and_notes_short_lived_reads_have_no_stale_cache() {
    let tmp = TempDir::new();
    let repo_dir = tmp.path().join("case");
    let source_dir = tmp.path().join("sources");
    fs::create_dir_all(&source_dir).unwrap();
    let guide_path = source_dir.join("指南.md");
    fs::write(&guide_path, "氯吡格雷术前停药建议至少5至7天。\n").unwrap();

    let repo = CaseRepo::init(&repo_dir).unwrap();
    let base_main = repo.main_head_oid().unwrap();
    let b = repo.create_branch("preview-test", base_main).unwrap();
    let b_head = b
        .write_file(base_main, "门诊/随访.md", "停药观察中。\n", "write followup")
        .unwrap();

    let eval = TestQuoteAndCalcEvaluator::with_dir(&source_dir);
    let obj_before = count_git_object_files(repo.git_dir());
    let gate = repo.main_gate();
    let preview = gate
        .preview_merge(
            "preview-test",
            Some(b_head),
            Some(base_main),
            &eval,
            Some(&source_dir),
        )
        .unwrap();
    let obj_after = count_git_object_files(repo.git_dir());

    assert_eq!(
        obj_after, obj_before,
        "preview_merge must add strictly 0 objects to .git/objects"
    );
    assert!(!preview.has_conflicts);
    assert_eq!(preview.diffs.len(), 1);
    assert_eq!(preview.diffs[0].path, "门诊/随访.md");
    assert_eq!(preview.diffs[0].kind, DiffChangeKind::Added);
    let preview_report = preview.verify_report.as_ref().expect("claims re-evaluated in memory");
    assert_eq!(preview_report.overall_status, CheckStatus::Unverified);
    assert!(preview_report.is_no_checks());
    assert!(
        !repo.git_dir().join(CLINICAL_VERIFY_NOTES_REF).exists(),
        "preview_merge must not write refs/notes/clinical-verify"
    );

    // run_verification writes notes and short-lived reads reflect latest replace immediately.
    let first_specs = vec![CheckSpec::VerifyQuote {
        id: "q1".into(),
        rel_path: "指南.md".into(),
        quote: "不存在的引文".into(),
        expected_sha256: None,
    }];
    set_claims(&repo, "preview-test", first_specs);
    let rep1 = gate
        .run_verification("preview-test", b_head, &eval, Some(&source_dir))
        .unwrap();
    assert_eq!(rep1.overall_status, CheckStatus::Fail);
    assert_eq!(
        repo.read_verify_note_for_commit(b_head)
            .unwrap()
            .unwrap()
            .overall_status,
        CheckStatus::Fail
    );

    // Replace note for the same commit -> immediate fresh read must see PASS (no stale cache).
    let second_specs = vec![CheckSpec::VerifyQuote {
        id: "q1".into(),
        rel_path: "指南.md".into(),
        quote: "停药建议至少5至7天".into(),
        expected_sha256: None,
    }];
    set_claims(&repo, "preview-test", second_specs);
    let rep2 = gate
        .run_verification("preview-test", b_head, &eval, Some(&source_dir))
        .unwrap();
    assert_eq!(rep2.overall_status, CheckStatus::Pass);
    assert_eq!(
        repo.read_verify_note_for_commit(b_head)
            .unwrap()
            .unwrap()
            .overall_status,
        CheckStatus::Pass
    );
}

#[test]
fn conflict_accuracy_auto_merge_vs_text_conflict_and_file_dir_conflict() {
    let tmp = TempDir::new();
    let repo = CaseRepo::init(tmp.path().join("case")).unwrap();
    let init_main = repo.main_head_oid().unwrap();

    // Seed shared baseline file on main via branch-seed.
    let seed = repo.create_branch("seed", init_main).unwrap();
    let seed_head = seed
        .write_file(
            init_main,
            "record.md",
            "line 1: header\nline 2: stable\nline 3: stable\nline 4: stable\nline 5: stable\nline 6: footer\n",
            "seed baseline",
        )
        .unwrap();
    let mut seed_req = ConfirmMergeRequest::new(
        "seed",
        seed_head,
        init_main,
        ClinicalKind::Visit,
        "2026-12-01",
        "doc",
        "s0",
        "Seed baseline",
    );
    seed_req.acknowledge_unverified = true;
    let gate = repo.main_gate();
    let seed_out = gate
        .confirm_and_merge(seed_req, &UnverifiedFallbackEvaluator, None)
        .unwrap();
    let main_base: gix::ObjectId = seed_out.merge_commit_oid.parse().unwrap();

    // Branch A modifies line 1; Branch B modifies line 6 -> non-overlapping edits auto-merge!
    let ba = repo.create_branch("edit-top", main_base).unwrap();
    let ba_head = ba
        .write_file(
            main_base,
            "record.md",
            "line 1: updated by A\nline 2: stable\nline 3: stable\nline 4: stable\nline 5: stable\nline 6: footer\n",
            "top edit",
        )
        .unwrap();
    let bb = repo.create_branch("edit-bottom", main_base).unwrap();
    let bb_head = bb
        .write_file(
            main_base,
            "record.md",
            "line 1: header\nline 2: stable\nline 3: stable\nline 4: stable\nline 5: stable\nline 6: updated by B\n",
            "bottom edit",
        )
        .unwrap();

    let mut req_a = ConfirmMergeRequest::new(
        "edit-top",
        ba_head,
        main_base,
        ClinicalKind::Visit,
        "2026-12-02",
        "doc",
        "s1",
        "Merge top edit",
    );
    req_a.acknowledge_unverified = true;
    let out_a = gate
        .confirm_and_merge(req_a, &UnverifiedFallbackEvaluator, None)
        .unwrap();
    let main_after_a: gix::ObjectId = out_a.merge_commit_oid.parse().unwrap();

    // Preview & merge edit-bottom onto main_after_a -> must NOT trigger false-positive conflict!
    let preview_ok = gate
        .preview_merge(
            "edit-bottom",
            Some(bb_head),
            Some(main_after_a),
            &UnverifiedFallbackEvaluator,
            None,
        )
        .unwrap();
    assert!(!preview_ok.has_conflicts, "non-overlapping edits must auto-merge without false positive");

    let mut req_b = ConfirmMergeRequest::new(
        "edit-bottom",
        bb_head,
        main_after_a,
        ClinicalKind::Visit,
        "2026-12-03",
        "doc",
        "s2",
        "Merge bottom edit",
    );
    req_b.acknowledge_unverified = true;
    let out_b = gate
        .confirm_and_merge(req_b, &UnverifiedFallbackEvaluator, None)
        .unwrap();
    let main_after_b: gix::ObjectId = out_b.merge_commit_oid.parse().unwrap();
    let merged_text = String::from_utf8(repo.read_main_file("record.md").unwrap().unwrap()).unwrap();
    assert!(merged_text.contains("updated by A") && merged_text.contains("updated by B"));

    // Real text conflict: two branches modify line 1 differently.
    let bc1 = repo.create_branch("conflict-1", main_after_b).unwrap();
    let bc1_head = bc1
        .write_file(
            main_after_b,
            "record.md",
            "line 1: conflict side 1\nline 2: stable\n",
            "c1",
        )
        .unwrap();
    let bc2 = repo.create_branch("conflict-2", main_after_b).unwrap();
    let bc2_head = bc2
        .write_file(
            main_after_b,
            "record.md",
            "line 1: conflict side 2\nline 2: stable\n",
            "c2",
        )
        .unwrap();

    let mut req_c1 = ConfirmMergeRequest::new(
        "conflict-1",
        bc1_head,
        main_after_b,
        ClinicalKind::Visit,
        "2026-12-04",
        "doc",
        "s3",
        "Merge c1",
    );
    req_c1.acknowledge_unverified = true;
    let main_after_c1: gix::ObjectId = gate
        .confirm_and_merge(req_c1, &UnverifiedFallbackEvaluator, None)
        .unwrap()
        .merge_commit_oid
        .parse()
        .unwrap();

    let preview_text_conflict = gate
        .preview_merge(
            "conflict-2",
            Some(bc2_head),
            Some(main_after_c1),
            &UnverifiedFallbackEvaluator,
            None,
        )
        .unwrap();
    assert!(preview_text_conflict.has_conflicts);
    assert!(preview_text_conflict.conflict_paths.contains(&"record.md".to_string()));

    let mut req_c2 = ConfirmMergeRequest::new(
        "conflict-2",
        bc2_head,
        main_after_c1,
        ClinicalKind::Visit,
        "2026-12-05",
        "doc",
        "s4",
        "Attempt c2 merge",
    );
    req_c2.acknowledge_unverified = true;
    let merge_err = gate
        .confirm_and_merge(req_c2, &UnverifiedFallbackEvaluator, None)
        .unwrap_err();
    assert!(matches!(merge_err, LedgerError::MergeConflict(_)));
    assert_eq!(repo.main_head_oid().unwrap(), main_after_c1);

    // File/Directory name conflict (EvasiveRenames under TreatAsUnresolved::git()).
    let bd_file = repo.create_branch("as-file", main_after_c1).unwrap();
    let bd_file_head = bd_file
        .write_file(main_after_c1, "plan", "file named plan\n", "add file plan")
        .unwrap();
    let bd_dir = repo.create_branch("as-dir", main_after_c1).unwrap();
    let bd_dir_head = bd_dir
        .write_file(main_after_c1, "plan/day1.md", "dir named plan\n", "add dir plan")
        .unwrap();

    let mut req_df = ConfirmMergeRequest::new(
        "as-file",
        bd_file_head,
        main_after_c1,
        ClinicalKind::Visit,
        "2026-12-06",
        "doc",
        "s5",
        "Merge file plan",
    );
    req_df.acknowledge_unverified = true;
    let main_after_df: gix::ObjectId = gate
        .confirm_and_merge(req_df, &UnverifiedFallbackEvaluator, None)
        .unwrap()
        .merge_commit_oid
        .parse()
        .unwrap();

    let preview_df = gate
        .preview_merge(
            "as-dir",
            Some(bd_dir_head),
            Some(main_after_df),
            &UnverifiedFallbackEvaluator,
            None,
        )
        .unwrap();
    assert!(
        preview_df.has_conflicts,
        "file/directory name conflict MUST be flagged unresolved under TreatAsUnresolved::git()"
    );

    let mut req_dir = ConfirmMergeRequest::new(
        "as-dir",
        bd_dir_head,
        main_after_df,
        ClinicalKind::Visit,
        "2026-12-07",
        "doc",
        "s6",
        "Attempt dir conflict merge",
    );
    req_dir.acknowledge_unverified = true;
    let err_df = gate
        .confirm_and_merge(req_dir, &UnverifiedFallbackEvaluator, None)
        .unwrap_err();
    assert!(matches!(err_df, LedgerError::MergeConflict(_)));
}

#[test]
fn three_light_gate_claims_zero_items_toctou_source_mutation_and_dual_parent_merge() {
    let tmp = TempDir::new();
    let repo_dir = tmp.path().join("case");
    let source_dir = tmp.path().join("sources");
    fs::create_dir_all(&source_dir).unwrap();
    let src_file = source_dir.join("骨伤教材.md");
    fs::write(&src_file, "颈椎病神经根型常表现为上肢放射性麻木。\n其余补充说明。\n").unwrap();

    let repo = CaseRepo::init(&repo_dir).unwrap();
    let main0 = repo.main_head_oid().unwrap();
    let gate = repo.main_gate();
    let eval = TestQuoteAndCalcEvaluator::with_dir(&source_dir);

    // 1) Confirm with no proposal/claims -> 0 items => pure clinical note:
    //    recorded honestly as UNVERIFIED (0/0/0, NEVER fail-open PASS) and allowed to post directly
    //    without ceremonial checkbox fatigue (only real missing/mutated sources require acknowledgement).
    let b0 = repo.create_branch("no-note-branch", main0).unwrap();
    let b0_head = b0
        .write_file(main0, "无核验记录.md", "纯主观记录\n", "draft")
        .unwrap();
    let req_pure = ConfirmMergeRequest::new(
        "no-note-branch",
        b0_head,
        main0,
        ClinicalKind::Visit,
        "2026-12-15",
        "rongyingwjr",
        "sess-1",
        "无校验纯临床草稿",
    );
    let pure_outcome = gate
        .confirm_and_merge(req_pure, &eval, Some(&source_dir))
        .expect("pure clinical note (0/0/0) should post directly without checkbox ceremony");
    assert_eq!(pure_outcome.report.overall_status, CheckStatus::Unverified);
    assert!(pure_outcome.report.is_no_checks());
    let main1 = repo.main_head_oid().unwrap();

    // 2) FAIL hard blocks even if acknowledge_unverified=true.
    let b_fail = repo.create_branch("fail-branch", main1).unwrap();
    let b_fail_head = b_fail
        .write_file(main1, "错引文记录.md", "篡改引文测试\n", "draft")
        .unwrap();
    let fail_specs = vec![CheckSpec::VerifyQuote {
        id: "bad-quote".into(),
        rel_path: "骨伤教材.md".into(),
        quote: "篡改后的引文内容".into(),
        expected_sha256: None,
    }];
    set_claims(&repo, "fail-branch", fail_specs);
    let rep_fail = gate
        .run_verification("fail-branch", b_fail_head, &eval, Some(&source_dir))
        .unwrap();
    assert_eq!(rep_fail.overall_status, CheckStatus::Fail);
    let mut req_fail = ConfirmMergeRequest::new(
        "fail-branch",
        b_fail_head,
        main1,
        ClinicalKind::Visit,
        "2026-12-15",
        "rongyingwjr",
        "sess-1",
        "尝试强合红灯",
    );
    req_fail.acknowledge_unverified = true;
    let err_fail = gate
        .confirm_and_merge(req_fail, &eval, Some(&source_dir))
        .unwrap_err();
    assert!(matches!(err_fail, LedgerError::VerificationFailed(_)));

    // 3) PASS verification, then mutate source file (KEEPING the quoted text intact!) ->
    //    TOCTOU guard catches live sha256 mismatch, downgrades that check to UNVERIFIED,
    //    and refuses silent green-light merge!
    let b1 = repo.create_branch("toctou-branch", main1).unwrap();
    let b1_head = b1
        .write_file(main1, "病历/颈椎病.md", "引用教材确认麻木表现。\n", "draft")
        .unwrap();
    let sha_v1 = compute_file_sha256(&src_file).unwrap();
    let pass_specs = vec![
        CheckSpec::VerifyQuote {
            id: "q1".into(),
            rel_path: "骨伤教材.md".into(),
            quote: "颈椎病神经根型常表现为上肢放射性麻木".into(),
            expected_sha256: Some(sha_v1),
        },
        CheckSpec::Calc {
            id: "c1".into(),
            expression: "(3+4+2+2+1+3 - (2+2+1+1+1+2)) / (17 - 9) * 100".into(),
            expected_result: Some("75.0".into()),
            precision: Some(1),
        },
    ];
    set_claims(&repo, "toctou-branch", pass_specs.clone());
    let rep_pass = gate
        .run_verification("toctou-branch", b1_head, &eval, Some(&source_dir))
        .unwrap();
    assert_eq!(rep_pass.overall_status, CheckStatus::Pass);

    // Mutate source file while keeping the quoted sentence intact!
    fs::write(
        &src_file,
        "颈椎病神经根型常表现为上肢放射性麻木。\n其余补充说明（已修改版本号）。\n",
    )
    .unwrap();

    let req_toctou = ConfirmMergeRequest::new(
        "toctou-branch",
        b1_head,
        main1,
        ClinicalKind::Visit,
        "2026-12-15",
        "rongyingwjr",
        "sess-2",
        "试探 TOCTOU 静默放行",
    );
    let err_toctou = gate
        .confirm_and_merge(req_toctou, &eval, Some(&source_dir))
        .unwrap_err();
    match err_toctou {
        LedgerError::UnverifiedRequiresAcknowledgement(downgraded) => {
            assert_eq!(downgraded.overall_status, CheckStatus::Unverified);
            assert_eq!(downgraded.pass_count, 1, "unaffected Calc check remains PASS");
            assert_eq!(downgraded.unverified_count, 1, "source-mutated check downgraded to UNVERIFIED");
            assert_eq!(downgraded.fail_count, 0);
        }
        other => panic!("expected UnverifiedRequiresAcknowledgement after TOCTOU, got {other:?}"),
    }

    // 4) Refresh the claims snapshot against updated source -> green PASS -> dual-parent merge.
    let sha_v2 = compute_file_sha256(&src_file).unwrap();
    let mut refreshed_specs = pass_specs;
    if let CheckSpec::VerifyQuote { expected_sha256, .. } = &mut refreshed_specs[0] {
        *expected_sha256 = Some(sha_v2);
    }
    set_claims(&repo, "toctou-branch", refreshed_specs);
    let rep_reverified = gate
        .run_verification("toctou-branch", b1_head, &eval, Some(&source_dir))
        .unwrap();
    assert_eq!(rep_reverified.overall_status, CheckStatus::Pass);

    let req_ok = ConfirmMergeRequest::new(
        "toctou-branch",
        b1_head,
        main1,
        ClinicalKind::Visit,
        "2026-12-15T10:00:00Z",
        "rongyingwjr",
        "sess-2",
        "初诊确认·留痕过账",
    );
    let outcome = gate
        .confirm_and_merge(req_ok, &eval, Some(&source_dir))
        .unwrap();
    assert!(outcome.branch_deleted);
    assert_eq!(outcome.report.overall_status, CheckStatus::Pass);

    // Merged branch ref deleted by default.
    assert!(repo.branch_handle("toctou-branch").is_err());

    // Dual-parent merge commit [main1, b1_head] + Trailers round-trip check.
    let history = repo.main_first_parent_history(10).unwrap();
    assert_eq!(history[0].commit_oid, outcome.merge_commit_oid);
    assert_eq!(
        history[0].parent_oids,
        vec![main1.to_string(), b1_head.to_string()]
    );
    let trailers = history[0].trailers.as_ref().unwrap();
    assert_eq!(trailers.kind, ClinicalKind::Visit);
    assert_eq!(trailers.confirmed_by, "rongyingwjr");
    assert_eq!(trailers.verified_summary, "PASS (pass=2, unverified=0, fail=0)");
    assert_eq!(trailers.verified_report_sha256, outcome.report.report_sha256);

    // Also verify raw gix_object trailers parsing on the commit object directly.
    let parsed = parse_posting_trailers(history[0].raw_message.as_bytes()).unwrap().unwrap();
    assert_eq!(parsed.session_ref, "sess-2");
}

#[test]
fn correction_rejects_non_first_parent_commit_and_preserves_old_record() {
    let tmp = TempDir::new();
    let repo = CaseRepo::init(tmp.path().join("case")).unwrap();
    let main0 = repo.main_head_oid().unwrap();
    let gate = repo.main_gate();

    // Branch 1 has two commits before merge: draft_commit_1 -> draft_commit_2.
    let b1 = repo.create_branch("visit-1", main0).unwrap();
    let draft_commit_1 = b1
        .write_file(main0, "病历.md", "初次草稿：误记左膝\n", "draft 1")
        .unwrap();
    let draft_commit_2 = b1
        .write_file(draft_commit_1, "病历.md", "误记左膝为半月板撕裂\n", "draft 2")
        .unwrap();

    let mut req1 = ConfirmMergeRequest::new(
        "visit-1",
        draft_commit_2,
        main0,
        ClinicalKind::Visit,
        "2026-12-10",
        "doctor",
        "s1",
        "过账误记记录",
    );
    req1.acknowledge_unverified = true;
    let out1 = gate
        .confirm_and_merge(req1, &UnverifiedFallbackEvaluator, None)
        .unwrap();
    let main1: gix::ObjectId = out1.merge_commit_oid.parse().unwrap();

    // Open correction branch.
    let b2 = repo.create_branch("correction-1", main1).unwrap();
    let b2_head = b2
        .write_file(main1, "病历.md", "更正：实为右膝内侧副韧带损伤\n", "correct")
        .unwrap();

    // Reject targeting draft_commit_2 (2nd-parent branch commit, NOT on main's first-parent chain!).
    let mut bad_corr = ConfirmMergeRequest::new(
        "correction-1",
        b2_head,
        main1,
        ClinicalKind::Correction,
        "2026-12-15",
        "doctor",
        "s2",
        "错误指向分支草稿的冲正",
    );
    bad_corr.corrects_commit = Some(draft_commit_2.to_string());
    bad_corr.acknowledge_unverified = true;
    let err = gate
        .confirm_and_merge(bad_corr, &UnverifiedFallbackEvaluator, None)
        .unwrap_err();
    assert!(matches!(err, LedgerError::InvalidCorrectionTarget(_)));

    // Valid correction targeting main1 (on main's first-parent chain).
    let mut good_corr = ConfirmMergeRequest::new(
        "correction-1",
        b2_head,
        main1,
        ClinicalKind::Correction,
        "2026-12-15",
        "doctor",
        "s2",
        "红字冲正膝关节侧别",
    );
    good_corr.corrects_commit = Some(main1.to_string());
    good_corr.acknowledge_unverified = true;
    let out2 = gate
        .confirm_and_merge(good_corr, &UnverifiedFallbackEvaluator, None)
        .unwrap();
    let main2: gix::ObjectId = out2.merge_commit_oid.parse().unwrap();

    // Old record at main1 is permanently preserved, and main2 traces back to main1 on first-parent chain.
    let old_text = String::from_utf8(
        repo.read_file_at_commit(main1, "病历.md")
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(old_text.contains("误记左膝"));

    let history = repo.main_first_parent_history(10).unwrap();
    assert_eq!(history[0].commit_oid, main2.to_string());
    assert_eq!(
        history[0].trailers.as_ref().unwrap().corrects_commit.as_deref(),
        Some(main1.to_string().as_str())
    );
    assert_eq!(history[1].commit_oid, main1.to_string());
}

#[test]
fn chinese_filenames_raw_utf8_no_octal_escape_and_case_insensitive_collision() {
    let tmp = TempDir::new();
    let repo = CaseRepo::init(tmp.path().join("case")).unwrap();
    let main0 = repo.main_head_oid().unwrap();

    let b = repo.create_branch("utf8-branch", main0).unwrap();
    let h1 = b
        .write_file(
            main0,
            "住院病历/2026-12-15_颈椎病（初诊）.md",
            "患者主诉颈肩痛。\n",
            "add chinese path",
        )
        .unwrap();

    let files = b.list_files().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "住院病历/2026-12-15_颈椎病（初诊）.md");
    assert!(
        !files[0].path.contains('\\'),
        "must output raw UTF-8 without gix-quote octal escapes"
    );

    let preview = repo
        .main_gate()
        .preview_merge(
            "utf8-branch",
            Some(h1),
            Some(main0),
            &UnverifiedFallbackEvaluator,
            None,
        )
        .unwrap();
    assert_eq!(
        preview.diffs[0].path,
        "住院病历/2026-12-15_颈椎病（初诊）.md"
    );

    // Case-insensitive collision rejection: same path differing only by ASCII case.
    let h2 = b
        .write_file(h1, "CheckNotes/Report.md", "v1\n", "add Report.md")
        .unwrap();
    let collision_err = b
        .write_file(h2, "checknotes/report.md", "v2\n", "collide")
        .unwrap_err();
    assert!(matches!(collision_err, LedgerError::CaseCollision { .. }));

    // File-vs-directory case collision rejection.
    let dir_collision = b
        .write_file(h2, "checknotes/report.md/sub.md", "v3\n", "dir collide")
        .unwrap_err();
    assert!(matches!(dir_collision, LedgerError::CaseCollision { .. }));

    // Helper unit check.
    let existing = std::collections::BTreeSet::from(["A/B.md".to_string()]);
    assert!(check_case_insensitive_collision(&existing, "a/b.md").is_err());
    assert!(check_case_insensitive_collision(&existing, "a/c.md").is_ok());
}

#[test]
fn stale_lock_detection_and_external_main_rewrite_monotonicity_warning() {
    let tmp = TempDir::new();
    let repo_dir = tmp.path().join("case");
    let repo = CaseRepo::init(&repo_dir).unwrap();
    let main0 = repo.main_head_oid().unwrap();

    // Advance main once so we have main1 > main0.
    let b = repo.create_branch("v1", main0).unwrap();
    let b_head = b.write_file(main0, "a.md", "v1\n", "v1").unwrap();
    let mut req = ConfirmMergeRequest::new(
        "v1",
        b_head,
        main0,
        ClinicalKind::Visit,
        "2026-12-15",
        "doc",
        "s1",
        "Advance main",
    );
    req.acknowledge_unverified = true;
    let out = repo
        .main_gate()
        .confirm_and_merge(req, &UnverifiedFallbackEvaluator, None)
        .unwrap();
    let main1: gix::ObjectId = out.merge_commit_oid.parse().unwrap();

    // Simulate stale .lock file under .git/refs/heads/
    let fake_lock = repo.git_dir().join("refs").join("heads").join("main.lock");
    fs::write(&fake_lock, b"").unwrap();
    let locks = inspect_stale_locks(repo.git_dir());
    assert_eq!(locks.len(), 1);
    assert!(locks[0].path.ends_with("main.lock"));
    assert!(locks[0].guidance.contains(".lock"));

    let reopened = CaseRepo::open(&repo_dir).unwrap();
    assert_eq!(reopened.stale_lock_files().len(), 1);
    assert!(matches!(
        reopened.main_monotonicity(),
        MainMonotonicityStatus::Monotonic { .. }
    ));
    fs::remove_file(&fake_lock).unwrap();

    // Simulate external non-fast-forward rewrite resetting refs/heads/main back to main0!
    let raw_repo = gix::ThreadSafeRepository::open_opts(
        &repo_dir,
        clinical_os::ledger::isolated_open_options(),
    )
    .unwrap()
    .to_thread_local();
    raw_repo
        .reference(
            "refs/heads/main",
            main0,
            gix::refs::transaction::PreviousValue::Any,
            "external rewrite",
        )
        .unwrap();

    let after_rewrite = CaseRepo::open(&repo_dir).unwrap();
    match after_rewrite.main_monotonicity() {
        MainMonotonicityStatus::ExternalRewriteDetected {
            last_known_main,
            current_main,
            warning,
        } => {
            assert_eq!(last_known_main, &main1.to_string());
            assert_eq!(current_main, &main0.to_string());
            assert!(warning.contains("外部工具"));
        }
        other => panic!("expected ExternalRewriteDetected, got {other:?}"),
    }
}

#[test]
fn concurrent_notes_writes_for_multiple_commits_succeed_without_cas_collision() {
    let tmp = TempDir::new();
    let repo = CaseRepo::init(tmp.path().join("case")).unwrap();
    let main0 = repo.main_head_oid().unwrap();
    let b = repo.create_branch("notes-race", main0).unwrap();

    let mut commits = Vec::new();
    let mut parent = main0;
    for i in 0..6 {
        parent = b
            .write_file(parent, &format!("f{i}.md"), format!("content {i}"), "step")
            .unwrap();
        commits.push(parent);
    }

    let tip = *commits.last().unwrap();
    set_claims(
        &repo,
        "notes-race",
        vec![CheckSpec::Calc {
            id: "tip-check".into(),
            expression: "(3+4+2+2+1+3 - (2+2+1+1+1+2)) / (17 - 9) * 100".into(),
            expected_result: Some("75.0".into()),
            precision: Some(1),
        }],
    );
    let tip_report = repo
        .main_gate()
        .run_verification(
            "notes-race",
            tip,
            &TestQuoteAndCalcEvaluator::none(),
            None,
        )
        .unwrap();
    assert_eq!(tip_report.overall_status, CheckStatus::Pass);

    // Concurrent direct notes writes across 6 distinct commits must ALL succeed with 0 CAS loss.
    let gix_ts = Arc::new(
        gix::ThreadSafeRepository::open_opts(
            repo.repo_dir(),
            clinical_os::ledger::isolated_open_options(),
        )
        .unwrap(),
    );
    let bar2 = Arc::new(Barrier::new(commits.len()));
    let note_handles: Vec<_> = commits
        .iter()
        .enumerate()
        .map(|(idx, &oid)| {
            let ts = Arc::clone(&gix_ts);
            let bar = Arc::clone(&bar2);
            std::thread::spawn(move || {
                let local = ts.to_thread_local();
                let report = clinical_os::ledger::VerifyReport::from_results(
                    oid.to_string(),
                    vec![],
                    vec![CheckResult {
                        spec_id: format!("s-{idx}"),
                        kind: CheckKind::Calc,
                        status: CheckStatus::Pass,
                        source_rel_path: None,
                        source_sha256: None,
                        detail: "ok".into(),
                        context_excerpt: None,
                    }],
                );
                bar.wait();
                clinical_os::ledger::notes::write_verify_note(&local, oid, &report)
            })
        })
        .collect();

    for h in note_handles {
        h.join().unwrap().unwrap();
    }

    for &oid in &commits {
        let read_back = repo.read_verify_note_for_commit(oid).unwrap().unwrap();
        assert_eq!(read_back.branch_head, oid.to_string());
        assert_eq!(read_back.overall_status, CheckStatus::Pass);
    }
}

#[test]
fn missing_merge_base_orphan_branch_is_rejected() {
    let tmp = TempDir::new();
    let repo_dir = tmp.path().join("case");
    let repo = CaseRepo::init(&repo_dir).unwrap();
    let main0 = repo.main_head_oid().unwrap();

    // Create an orphan commit on refs/heads/orphan directly via gix ODB (no parent!).
    let raw = gix::ThreadSafeRepository::open_opts(
        &repo_dir,
        clinical_os::ledger::isolated_open_options(),
    )
    .unwrap()
    .to_thread_local();
    let sig = gix::actor::Signature {
        name: "Test".into(),
        email: "t@t".into(),
        time: gix::date::Time::new(1700000000, 0),
    };
    let mut tb1 = gix::date::parse::TimeBuf::default();
    let mut tb2 = gix::date::parse::TimeBuf::default();
    let blob = raw.write_blob(b"orphan").unwrap().detach();
    let mut ed = raw.edit_tree(raw.empty_tree().id).unwrap();
    ed.upsert("orphan.md", gix::objs::tree::EntryKind::Blob, blob)
        .unwrap();
    let tree = ed.write().unwrap().detach();
    let orphan_oid = raw
        .new_commit_as(
            sig.to_ref(&mut tb1),
            sig.to_ref(&mut tb2),
            "orphan root",
            tree,
            Vec::<gix::ObjectId>::new(),
        )
        .unwrap()
        .id;
    raw.reference(
        "refs/heads/orphan",
        orphan_oid,
        gix::refs::transaction::PreviousValue::MustNotExist,
        "create orphan",
    )
    .unwrap();

    let err = repo
        .main_gate()
        .preview_merge(
            "orphan",
            Some(orphan_oid),
            Some(main0),
            &UnverifiedFallbackEvaluator,
            None,
        )
        .unwrap_err();
    assert!(
        matches!(err, LedgerError::MissingMergeBase(_)),
        "expected MissingMergeBase for unrelated orphan branch, got {err:?}"
    );
}

#[test]
fn branch_ancestry_and_claims_never_fold_contract() {
    let tmp = TempDir::new();
    let repo_dir = tmp.path().join("case");
    let source_dir = tmp.path().join("sources");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(
        source_dir.join("A.md"),
        "颈椎病神经根型常表现为上肢放射性麻木。\n",
    )
    .unwrap();
    fs::write(
        source_dir.join("B.md"),
        "择期侵入性操作前需核对停药洗脱期。\n",
    )
    .unwrap();

    let repo = CaseRepo::init(&repo_dir).unwrap();
    let main0 = repo.main_head_oid().unwrap();
    let gate = repo.main_gate();
    let eval = TestQuoteAndCalcEvaluator::with_dir(&source_dir);

    // 1) Branch ancestry includes base + all branch commits, even when main advances in parallel,
    //    and isolates a recreated same-name branch after merge.
    let v1 = repo.create_branch("visit-1", main0).unwrap();
    let eq_same = repo.branch_ancestry_oids(main0, main0).unwrap();
    assert_eq!(eq_same.len(), 1);
    assert!(eq_same.contains(&main0.to_string()));

    let v1_c1 = v1.write_file(main0, "draft1.md", "v1\n", "c1").unwrap();
    let v1_c2 = v1.write_file(v1_c1, "draft2.md", "v2\n", "c2").unwrap();

    // Parallel branch merges into main advancing main0 -> main1
    let other = repo.create_branch("other", main0).unwrap();
    let other_c1 = other.write_file(main0, "other.md", "o\n", "other").unwrap();
    gate.confirm_and_merge(
        ConfirmMergeRequest::new(
            "other",
            other_c1,
            main0,
            ClinicalKind::Visit,
            "2026-12-15",
            "rongyingwjr",
            "s0",
            "parallel post",
        ),
        &eval,
        Some(&source_dir),
    )
    .unwrap();
    let main1 = repo.main_head_oid().unwrap();

    let v1_lineage = repo.branch_ancestry_oids(v1_c2, main1).unwrap();
    assert_eq!(v1_lineage.len(), 3);
    assert!(v1_lineage.contains(&main0.to_string()));
    assert!(v1_lineage.contains(&v1_c1.to_string()));
    assert!(v1_lineage.contains(&v1_c2.to_string()));
    assert!(!v1_lineage.contains(&main1.to_string()));

    // 2) Same-source FAIL + PASS claims: every claim is kept, and FAIL is NEVER swallowed by a
    //    later PASS on the same source. The gate hard-blocks even with acknowledge_unverified=true.
    let retry_specs = vec![
        CheckSpec::VerifyQuote {
            id: "q-typo".into(),
            rel_path: "A.md".into(),
            quote: "错误手滑引文".into(),
            expected_sha256: None,
        },
        CheckSpec::VerifyQuote {
            id: "q-ok-1".into(),
            rel_path: "A.md".into(),
            quote: "颈椎病神经根型常表现为上肢放射性麻木".into(),
            expected_sha256: None,
        },
        CheckSpec::VerifyQuote {
            id: "q-ok-2".into(),
            rel_path: "A.md".into(),
            quote: "颈椎病神经根型常表现为上肢放射性麻木".into(),
            expected_sha256: None,
        },
        CheckSpec::Calc {
            id: "c-1".into(),
            expression: "(15 - 9) / (17 - 9) * 100".into(),
            expected_result: Some("75.0".into()),
            precision: Some(1),
        },
        CheckSpec::Calc {
            id: "c-2".into(),
            expression: "(15 - 9) / (17 - 9) * 100".into(),
            expected_result: Some("75.0".into()),
            precision: Some(1),
        },
    ];
    set_claims(&repo, "visit-1", retry_specs.clone());
    let rep_unfolded = gate
        .run_verification("visit-1", v1_c2, &eval, Some(&source_dir))
        .unwrap();
    assert_eq!(rep_unfolded.overall_status, CheckStatus::Fail);
    assert_eq!(rep_unfolded.pass_count, 4);
    assert_eq!(rep_unfolded.fail_count, 1);
    assert_eq!(rep_unfolded.results.len(), 5);
    assert_eq!(rep_unfolded.results[0].spec_id, "q-typo");
    assert_eq!(rep_unfolded.results[0].status, CheckStatus::Fail);
    assert_eq!(rep_unfolded.results[1].spec_id, "q-ok-1");
    assert_eq!(rep_unfolded.results[2].spec_id, "q-ok-2");
    assert_eq!(rep_unfolded.results[3].spec_id, "c-1");
    assert_eq!(rep_unfolded.results[4].spec_id, "c-2");

    let mut blocked_req = ConfirmMergeRequest::new(
        "visit-1",
        v1_c2,
        main1,
        ClinicalKind::Visit,
        "2026-12-15",
        "rongyingwjr",
        "s1",
        "红灯：同源 PASS 不得吞没 FAIL",
    );
    blocked_req.acknowledge_unverified = true;
    let blocked_err = gate
        .confirm_and_merge(blocked_req, &eval, Some(&source_dir))
        .unwrap_err();
    assert!(
        matches!(blocked_err, LedgerError::VerificationFailed(ref r) if r.overall_status == CheckStatus::Fail),
        "same-source PASS must never swallow FAIL; got {blocked_err:?}"
    );
    assert_eq!(repo.main_head_oid().unwrap(), main1);

    // 3) Trailing FAIL after PASS on same source MUST still hard-block!
    let pass_then_fail = vec![
        CheckSpec::VerifyQuote {
            id: "q-ok".into(),
            rel_path: "A.md".into(),
            quote: "颈椎病神经根型常表现为上肢放射性麻木".into(),
            expected_sha256: None,
        },
        CheckSpec::VerifyQuote {
            id: "q-bad-later".into(),
            rel_path: "A.md".into(),
            quote: "末尾篡改引文".into(),
            expected_sha256: None,
        },
    ];
    set_claims(&repo, "visit-1", pass_then_fail);
    let rep_ptf = gate
        .run_verification("visit-1", v1_c2, &eval, Some(&source_dir))
        .unwrap();
    assert_eq!(rep_ptf.overall_status, CheckStatus::Fail);
    assert_eq!(rep_ptf.fail_count, 1);
    assert_eq!(rep_ptf.pass_count, 1);

    // 4) Cross-source A.md FAIL + B.md PASS MUST NOT fold!
    let cross_source = vec![
        CheckSpec::VerifyQuote {
            id: "q-a-fail".into(),
            rel_path: "A.md".into(),
            quote: "A源错引".into(),
            expected_sha256: None,
        },
        CheckSpec::VerifyQuote {
            id: "q-b-pass".into(),
            rel_path: "B.md".into(),
            quote: "择期侵入性操作前需核对停药洗脱期".into(),
            expected_sha256: None,
        },
    ];
    set_claims(&repo, "visit-1", cross_source);
    let rep_cross = gate
        .run_verification("visit-1", v1_c2, &eval, Some(&source_dir))
        .unwrap();
    assert_eq!(rep_cross.overall_status, CheckStatus::Fail);
    assert_eq!(rep_cross.fail_count, 1);
    assert_eq!(rep_cross.pass_count, 1);

    // 5) Unverified never folded; Calc Fail never folded by VerifyQuote Pass
    let unverified_and_calc_fail = vec![
        CheckSpec::VerifyQuote {
            id: "q-missing".into(),
            rel_path: "missing.md".into(),
            quote: "任意".into(),
            expected_sha256: None,
        },
        CheckSpec::Calc {
            id: "c-bad".into(),
            expression: "1 + 1".into(),
            expected_result: Some("999".into()),
            precision: None,
        },
        CheckSpec::VerifyQuote {
            id: "q-a-ok".into(),
            rel_path: "A.md".into(),
            quote: "颈椎病神经根型常表现为上肢放射性麻木".into(),
            expected_sha256: None,
        },
    ];
    set_claims(&repo, "visit-1", unverified_and_calc_fail);
    let rep_mix = gate
        .run_verification("visit-1", v1_c2, &eval, Some(&source_dir))
        .unwrap();
    assert_eq!(rep_mix.overall_status, CheckStatus::Fail);
    assert_eq!(rep_mix.unverified_count, 1);
    assert_eq!(rep_mix.fail_count, 1);
    assert_eq!(rep_mix.pass_count, 1);

    // Refresh with a clean claims snapshot, merge visit-1, then recreate branch `visit-1`:
    // ancestry must NOT contain v1_c1/v1_c2.
    set_claims(
        &repo,
        "visit-1",
        vec![retry_specs[1].clone(), retry_specs[3].clone()],
    );
    let rep_clean = gate
        .run_verification("visit-1", v1_c2, &eval, Some(&source_dir))
        .unwrap();
    assert_eq!(rep_clean.overall_status, CheckStatus::Pass);
    assert_eq!(rep_clean.pass_count, 2);
    gate.confirm_and_merge(
        ConfirmMergeRequest::new(
            "visit-1",
            v1_c2,
            main1,
            ClinicalKind::Visit,
            "2026-12-15",
            "rongyingwjr",
            "s1",
            "merge visit-1",
        ),
        &eval,
        Some(&source_dir),
    )
    .unwrap();
    let main2 = repo.main_head_oid().unwrap();
    let v1_reborn = repo.create_branch("visit-1", main2).unwrap();
    let v1_reborn_c1 = v1_reborn
        .write_file(main2, "new.md", "fresh\n", "fresh")
        .unwrap();
    let reborn_lineage = repo.branch_ancestry_oids(v1_reborn_c1, main2).unwrap();
    assert!(reborn_lineage.contains(&main2.to_string()));
    assert!(reborn_lineage.contains(&v1_reborn_c1.to_string()));
    assert!(!reborn_lineage.contains(&main0.to_string()));
    assert!(!reborn_lineage.contains(&v1_c1.to_string()));
    assert!(!reborn_lineage.contains(&v1_c2.to_string()));
}

#[test]
fn t5_reverification_keeps_every_claim_and_stale_hash_stays_unverified() {
    let tmp = TempDir::new();
    let repo_dir = tmp.path().join("case");
    let source_dir = tmp.path().join("sources");
    fs::create_dir_all(&source_dir).unwrap();
    let file_a = source_dir.join("A.md");
    let file_b = source_dir.join("B.md");
    fs::write(&file_a, "原文v1：神经根型颈椎病。\n").unwrap();
    fs::write(&file_b, "另一份真源：洗脱期需核对。\n").unwrap();

    let sha_a_v1 = compute_file_sha256(&file_a).unwrap();
    let sha_b = compute_file_sha256(&file_b).unwrap();

    // Source A is updated to v2 on disk
    fs::write(&file_a, "原文v2：神经根型颈椎病（修订版）。\n").unwrap();
    let sha_a_v2 = compute_file_sha256(&file_a).unwrap();
    assert_ne!(sha_a_v1, sha_a_v2);

    let repo = CaseRepo::init(&repo_dir).unwrap();
    let main0 = repo.main_head_oid().unwrap();
    let branch = repo.create_branch("visit-t5", main0).unwrap();
    let c1 = branch
        .write_file(main0, "note.md", "v2 citation\n", "draft")
        .unwrap();
    let gate = repo.main_gate();
    let eval = TestQuoteAndCalcEvaluator::with_dir(&source_dir);

    // 1) Stale v1 UNVERIFIED and current v2 PASS on the same source both stay (no folding).
    let specs_reverified = vec![
        CheckSpec::VerifyQuote {
            id: "q-a-v1".into(),
            rel_path: "A.md".into(),
            quote: "原文v1：神经根型颈椎病".into(),
            expected_sha256: Some(sha_a_v1.clone()),
        },
        CheckSpec::VerifyQuote {
            id: "q-a-v2".into(),
            rel_path: "A.md".into(),
            quote: "原文v2：神经根型颈椎病（修订版）".into(),
            expected_sha256: Some(sha_a_v2.clone()),
        },
    ];
    set_claims(&repo, "visit-t5", specs_reverified);
    let rep_mixed = gate
        .run_verification("visit-t5", c1, &eval, Some(&source_dir))
        .unwrap();
    assert_eq!(rep_mixed.overall_status, CheckStatus::Unverified);
    assert_eq!(rep_mixed.pass_count, 1);
    assert_eq!(rep_mixed.unverified_count, 1);
    assert_eq!(rep_mixed.results.len(), 2);
    assert_eq!(rep_mixed.results[0].spec_id, "q-a-v1");
    assert_eq!(rep_mixed.results[0].status, CheckStatus::Unverified);
    assert_eq!(rep_mixed.results[1].spec_id, "q-a-v2");
    assert_eq!(rep_mixed.results[1].status, CheckStatus::Pass);

    // 2) Stale v1 UNVERIFIED with NO later PASS on A.md -> stays UNVERIFIED (even if B.md passed)
    let specs_unreverified = vec![
        CheckSpec::VerifyQuote {
            id: "q-a-stale".into(),
            rel_path: "A.md".into(),
            quote: "原文v1：神经根型颈椎病".into(),
            expected_sha256: Some(sha_a_v1.clone()),
        },
        CheckSpec::VerifyQuote {
            id: "q-b-pass".into(),
            rel_path: "B.md".into(),
            quote: "另一份真源：洗脱期需核对".into(),
            expected_sha256: Some(sha_b.clone()),
        },
    ];
    set_claims(&repo, "visit-t5", specs_unreverified);
    let rep_unver = gate
        .run_verification("visit-t5", c1, &eval, Some(&source_dir))
        .unwrap();
    assert_eq!(rep_unver.overall_status, CheckStatus::Unverified);
    assert_eq!(rep_unver.unverified_count, 1);
    assert_eq!(rep_unver.pass_count, 1);
    assert_eq!(rep_unver.results.len(), 2);

    // 3) Trailing stale UNVERIFIED after PASS MUST NOT fold!
    let specs_trailing_stale = vec![
        CheckSpec::VerifyQuote {
            id: "q-a-v2".into(),
            rel_path: "A.md".into(),
            quote: "原文v2：神经根型颈椎病（修订版）".into(),
            expected_sha256: Some(sha_a_v2.clone()),
        },
        CheckSpec::VerifyQuote {
            id: "q-a-stale-after".into(),
            rel_path: "A.md".into(),
            quote: "原文v1：神经根型颈椎病".into(),
            expected_sha256: Some(sha_a_v1.clone()),
        },
    ];
    set_claims(&repo, "visit-t5", specs_trailing_stale);
    let rep_trailing = gate
        .run_verification("visit-t5", c1, &eval, Some(&source_dir))
        .unwrap();
    assert_eq!(rep_trailing.overall_status, CheckStatus::Unverified);
    assert_eq!(rep_trailing.unverified_count, 1);
    assert_eq!(rep_trailing.pass_count, 1);
    assert_eq!(rep_trailing.results.len(), 2);
    assert_eq!(rep_trailing.results[0].spec_id, "q-a-v2");
    assert_eq!(rep_trailing.results[0].status, CheckStatus::Pass);
    assert_eq!(rep_trailing.results[1].spec_id, "q-a-stale-after");
    assert_eq!(rep_trailing.results[1].status, CheckStatus::Unverified);

    // 4) Missing source (source_sha256 == None) MUST NOT fold!
    let specs_missing = vec![
        CheckSpec::VerifyQuote {
            id: "q-missing".into(),
            rel_path: "Missing.md".into(),
            quote: "任意".into(),
            expected_sha256: Some(sha_a_v1),
        },
        CheckSpec::VerifyQuote {
            id: "q-a-v2".into(),
            rel_path: "A.md".into(),
            quote: "原文v2：神经根型颈椎病（修订版）".into(),
            expected_sha256: Some(sha_a_v2),
        },
    ];
    set_claims(&repo, "visit-t5", specs_missing);
    let rep_missing = gate
        .run_verification("visit-t5", c1, &eval, Some(&source_dir))
        .unwrap();
    assert_eq!(rep_missing.overall_status, CheckStatus::Unverified);
    assert_eq!(rep_missing.unverified_count, 1);
    assert_eq!(rep_missing.pass_count, 1);
    assert_eq!(rep_missing.results.len(), 2);
}
