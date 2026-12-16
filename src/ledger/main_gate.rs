use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{SecondsFormat, Utc};
use gix::bstr::ByteSlice;
use gix::merge::tree::TreatAsUnresolved;
use gix::object::tree::diff::ChangeDetached;
use gix::prelude::TreeDiffChangeExt;
use gix::refs::transaction::{PreviousValue, RefEdit};
use gix::refs::{FullName, Target};
use serde::{Deserialize, Serialize};

use super::branch::{
    load_merge_proposal_draft_for_branch, remove_proposal_draft_if_exists,
    validate_working_branch_name,
};
use super::case_id::write_last_known_main;
use super::notes::write_verify_note;
use super::trailers::{format_commit_message_with_trailers, ClinicalKind, PostingMetadata};
use super::verify_model::{
    CheckEvaluator, CheckResult, CheckStatus, LiveSourceSha256, VerifyReport,
};
use super::{default_actor_signature, map_gix_ref_error, LedgerError, MAIN_REF_NAME};

/// Type of change for a file in a merge preview diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffChangeKind {
    Added,
    Deleted,
    Modified,
    Renamed,
}

/// Structured per-file diff entry rendered with raw UTF-8 paths (never octal-escaped).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiffEntry {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub kind: DiffChangeKind,
    pub is_binary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unified_diff: Option<String>,
}

/// Dry-run merge preview outcome executed purely in `repo.with_object_memory()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergePreview {
    pub branch_name: String,
    pub main_head: String,
    pub branch_head: String,
    pub merge_base: String,
    pub has_conflicts: bool,
    pub conflict_paths: Vec<String>,
    pub diffs: Vec<FileDiffEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_report: Option<VerifyReport>,
}

/// Request parameters for human `确认·留痕并合并` via `MainGate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmMergeRequest {
    pub branch_name: String,
    pub expected_branch_head: gix::ObjectId,
    pub expected_main_head: gix::ObjectId,
    pub kind: ClinicalKind,
    pub occurred_at: String,
    pub corrects_commit: Option<String>,
    pub confirmed_by: String,
    pub session_ref: String,
    pub subject: String,
    pub body: Option<String>,
    pub acknowledge_unverified: bool,
    pub delete_branch: bool,
}

impl ConfirmMergeRequest {
    /// Create a standard request with `delete_branch = true` by default (per `INVARIANTS.md`).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        branch_name: impl Into<String>,
        expected_branch_head: gix::ObjectId,
        expected_main_head: gix::ObjectId,
        kind: ClinicalKind,
        occurred_at: impl Into<String>,
        confirmed_by: impl Into<String>,
        session_ref: impl Into<String>,
        subject: impl Into<String>,
    ) -> Self {
        Self {
            branch_name: branch_name.into(),
            expected_branch_head,
            expected_main_head,
            kind,
            occurred_at: occurred_at.into(),
            corrects_commit: None,
            confirmed_by: confirmed_by.into(),
            session_ref: session_ref.into(),
            subject: subject.into(),
            body: None,
            acknowledge_unverified: false,
            delete_branch: true,
        }
    }
}

/// Outcome returned when `MainGate::confirm_and_merge` commits a dual-parent posting onto `main`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmMergeOutcome {
    pub merge_commit_oid: String,
    pub previous_main_oid: String,
    pub merged_branch_oid: String,
    pub branch_deleted: bool,
    pub report: VerifyReport,
}

/// Human-only posting gate that holds the exclusive capability to advance `refs/heads/main`.
///
/// MUST NEVER be exposed as an LLM tool.
#[derive(Clone)]
pub struct MainGate {
    repo: Arc<gix::ThreadSafeRepository>,
    git_dir: PathBuf,
}

impl std::fmt::Debug for MainGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MainGate")
            .field("git_dir", &self.git_dir)
            .finish()
    }
}

impl MainGate {
    pub(crate) fn new(repo: Arc<gix::ThreadSafeRepository>, git_dir: PathBuf) -> Self {
        Self { repo, git_dir }
    }

    /// Run a strictly in-memory three-way dry-run merge (`repo.with_object_memory()`),
    /// writing ZERO disk objects to `.git/objects` and ZERO notes.
    pub fn preview_merge(
        &self,
        branch_name: &str,
        expected_branch_head: Option<gix::ObjectId>,
        expected_main_head: Option<gix::ObjectId>,
        evaluator: &dyn CheckEvaluator,
        live_source: Option<&dyn LiveSourceSha256>,
    ) -> Result<MergePreview, LedgerError> {
        let branch_ref = validate_working_branch_name(branch_name)?;
        let disk_repo = self.repo.to_thread_local();
        let main_oid = resolve_ref_oid(&disk_repo, MAIN_REF_NAME)?;
        let branch_oid = resolve_ref_oid(
            &disk_repo,
            branch_ref
                .as_bstr()
                .to_str()
                .map_err(|_| LedgerError::InvalidRefName("分支引用非合法 UTF-8".into()))?,
        )
        .map_err(|err| match err {
            LedgerError::RefNotFound(_) => LedgerError::BranchNotFound(branch_name.to_string()),
            other => other,
        })?;

        if let Some(exp) = expected_main_head {
            if main_oid != exp {
                return Err(LedgerError::MainHeadDrifted {
                    expected: exp.to_string(),
                    actual: main_oid.to_string(),
                });
            }
        }
        if let Some(exp) = expected_branch_head {
            if branch_oid != exp {
                return Err(LedgerError::BranchHeadDrifted {
                    branch: branch_name.to_string(),
                    expected: exp.to_string(),
                    actual: branch_oid.to_string(),
                });
            }
        }

        // Re-evaluate the current proposal.claims against live disk without writing notes.
        let report = self.evaluate_current_claims(
            branch_name,
            branch_oid,
            evaluator,
            live_source,
        )?;

        // Perform dry-run three-way merge strictly inside an in-memory ODB overlay.
        let mem_repo = disk_repo.with_object_memory();
        let tree_opts = mem_repo
            .tree_merge_options()
            .map_err(|err| LedgerError::git("构建 tree_merge_options 失败", err))?;
        let merge_opts = gix::merge::commit::Options::from(tree_opts)
            .with_allow_missing_merge_base(false);

        let labels = gix::merge::blob::builtin_driver::text::Labels {
            ancestor: Some("base".into()),
            current: Some("main".into()),
            other: Some(branch_name.into()),
        };

        let mut outcome = mem_repo
            .merge_commits(main_oid, branch_oid, labels, merge_opts)
            .map_err(|err| map_merge_error("试合并分支失败", err))?;

        let merge_base = outcome
            .merge_bases
            .as_ref()
            .map(|bases| bases.head.to_string())
            .unwrap_or_default();

        let has_conflicts = outcome
            .tree_merge
            .has_unresolved_conflicts(TreatAsUnresolved::git());
        let conflict_paths = collect_unresolved_conflict_paths(&outcome.tree_merge.conflicts)?;

        let main_tree = mem_repo
            .find_commit(main_oid)
            .map_err(|err| LedgerError::git("读取 main 提交失败", err))?
            .tree()
            .map_err(|err| LedgerError::git("读取 main 树失败", err))?;

        let target_tree = if has_conflicts {
            mem_repo
                .find_commit(branch_oid)
                .map_err(|err| LedgerError::git("读取分支提交失败", err))?
                .tree()
                .map_err(|err| LedgerError::git("读取分支树失败", err))?
        } else {
            let merged_tree_id = outcome
                .tree_merge
                .tree
                .write()
                .map_err(|err| LedgerError::git("写入内存合并树失败", err))?
                .detach();
            mem_repo
                .find_tree(merged_tree_id)
                .map_err(|err| LedgerError::git("读取内存合并树失败", err))?
        };

        let diffs = compute_tree_diffs(&mem_repo, &main_tree, &target_tree)?;

        Ok(MergePreview {
            branch_name: branch_name.to_string(),
            main_head: main_oid.to_string(),
            branch_head: branch_oid.to_string(),
            merge_base,
            has_conflicts,
            conflict_paths,
            diffs,
            verify_report: Some(report),
        })
    }

    /// Re-evaluate the current branch's `MergeProposalDraft.claims` against live disk sources
    /// and write the resulting `VerifyReport` into `refs/notes/clinical-verify` bound to
    /// `branch_head`. No proposal or empty claims means 0 checked items.
    pub fn run_verification(
        &self,
        branch_name: &str,
        branch_head: gix::ObjectId,
        evaluator: &dyn CheckEvaluator,
        live_source: Option<&dyn LiveSourceSha256>,
    ) -> Result<VerifyReport, LedgerError> {
        let branch_ref = validate_working_branch_name(branch_name)?;
        let repo = self.repo.to_thread_local();
        let current_branch_oid = resolve_ref_oid(
            &repo,
            branch_ref
                .as_bstr()
                .to_str()
                .map_err(|_| LedgerError::InvalidRefName("分支引用非合法 UTF-8".into()))?,
        )
        .map_err(|err| match err {
            LedgerError::RefNotFound(_) => LedgerError::BranchNotFound(branch_name.to_string()),
            other => other,
        })?;

        if current_branch_oid != branch_head {
            return Err(LedgerError::BranchHeadDrifted {
                branch: branch_name.to_string(),
                expected: branch_head.to_string(),
                actual: current_branch_oid.to_string(),
            });
        }

        let report = self.evaluate_current_claims(
            branch_name,
            branch_head,
            evaluator,
            live_source,
        )?;
        write_verify_note(&repo, branch_head, &report)?;
        Ok(report)
    }

    /// Evaluate the current `MergeProposalDraft.claims` at `branch_head` with zero folding:
    /// every claim yields its own result. A non-empty snapshot declared at an older HEAD is
    /// marked stale (FAIL still blocks; otherwise overall status becomes UNVERIFIED).
    fn evaluate_current_claims(
        &self,
        branch_name: &str,
        branch_head: gix::ObjectId,
        evaluator: &dyn CheckEvaluator,
        live_source: Option<&dyn LiveSourceSha256>,
    ) -> Result<VerifyReport, LedgerError> {
        let draft = load_merge_proposal_draft_for_branch(&self.git_dir, branch_name)?;
        let claims = draft.as_ref().map(|d| d.claims.clone()).unwrap_or_default();
        let declared_at_head = draft
            .as_ref()
            .map(|d| d.declared_at_head.clone())
            .unwrap_or_default();
        let claims_stale =
            !claims.is_empty() && declared_at_head != branch_head.to_string();
        let results: Vec<CheckResult> = claims
            .iter()
            .map(|spec| evaluator.evaluate(spec))
            .collect();
        let report = VerifyReport::from_results(branch_head.to_string(), claims, results)
            .apply_live_source_toctou_check(live_source);
        Ok(if claims_stale {
            report.mark_claims_stale()
        } else {
            report
        })
    }

    /// Execute the human `确认·留痕并合并` gate:
    /// - Rejects drifted `expected_branch_head` or `expected_main_head`
    /// - Validates `Corrects-Commit` lies on `main`'s first-parent chain for `correction`
    /// - Re-runs the current `proposal.claims` against live disk (no proposal -> 0 checked items)
    /// - Re-checks every check's `source_sha256` against live disk SHA-256 (TOCTOU guard), and
    ///   treats a non-empty snapshot declared at an older HEAD as stale (FAIL still blocks)
    /// - Hard-blocks `FAIL`; requires `acknowledge_unverified == true` for real `UNVERIFIED`
    ///   warnings (`unverified_count > 0`, e.g. missing/mutated source), while allowing pure
    ///   clinical notes (`0/0/0`, still recorded as `UNVERIFIED` and never `PASS`) to post directly
    /// - Performs real ODB three-way merge and re-asserts `!has_unresolved_conflicts`
    /// - Creates dual-parent commit `[current_main_oid, current_branch_oid]` with Trailers
    /// - Atomically advances `refs/heads/main` with `PreviousValue::MustExistAndMatch`
    /// - Deletes merged branch ref by default (`req.delete_branch`)
    pub fn confirm_and_merge(
        &self,
        req: ConfirmMergeRequest,
        evaluator: &dyn CheckEvaluator,
        live_source: Option<&dyn LiveSourceSha256>,
    ) -> Result<ConfirmMergeOutcome, LedgerError> {
        let branch_ref = validate_working_branch_name(&req.branch_name)?;
        let branch_ref_str = branch_ref
            .as_bstr()
            .to_str()
            .map_err(|_| LedgerError::InvalidRefName("分支引用非合法 UTF-8".into()))?
            .to_string();

        let mut repo = self.repo.to_thread_local();
        let current_main_oid = resolve_ref_oid(&repo, MAIN_REF_NAME)?;
        let current_branch_oid = resolve_ref_oid(&repo, &branch_ref_str).map_err(|err| match err {
            LedgerError::RefNotFound(_) => LedgerError::BranchNotFound(req.branch_name.clone()),
            other => other,
        })?;

        if current_main_oid != req.expected_main_head {
            return Err(LedgerError::MainHeadDrifted {
                expected: req.expected_main_head.to_string(),
                actual: current_main_oid.to_string(),
            });
        }
        if current_branch_oid != req.expected_branch_head {
            return Err(LedgerError::BranchHeadDrifted {
                branch: req.branch_name.clone(),
                expected: req.expected_branch_head.to_string(),
                actual: current_branch_oid.to_string(),
            });
        }

        // Validate correction ancestry strictly on `main`'s first-parent chain.
        validate_correction_ancestry(&repo, current_main_oid, req.kind, req.corrects_commit.as_deref())?;

        // Always re-evaluate the current proposal.claims against live disk and persist the
        // authoritative note for this branch HEAD before applying the three-light gate.
        let effective_report = self.evaluate_current_claims(
            &req.branch_name,
            current_branch_oid,
            evaluator,
            live_source,
        )?;
        write_verify_note(&repo, current_branch_oid, &effective_report)?;

        match effective_report.overall_status {
            CheckStatus::Fail => {
                return Err(LedgerError::VerificationFailed(effective_report));
            }
            CheckStatus::Unverified
                if !effective_report.is_no_checks() && !req.acknowledge_unverified =>
            {
                return Err(LedgerError::UnverifiedRequiresAcknowledgement(effective_report));
            }
            CheckStatus::Pass | CheckStatus::Unverified => {}
        }

        let confirmed_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        let posting_meta = PostingMetadata {
            kind: req.kind,
            occurred_at: req.occurred_at.clone(),
            corrects_commit: req.corrects_commit.clone(),
            confirmed_by: req.confirmed_by.clone(),
            confirmed_at,
            verified_summary: effective_report.summary_trailer(),
            verified_report_sha256: effective_report.report_sha256.clone(),
            session_ref: req.session_ref.clone(),
        };
        let commit_message = format_commit_message_with_trailers(
            &req.subject,
            req.body.as_deref(),
            &posting_meta,
        )?;

        // Real ODB three-way merge with unresolved conflict re-assertion.
        let tree_opts = repo
            .tree_merge_options()
            .map_err(|err| LedgerError::git("构建 tree_merge_options 失败", err))?;
        let merge_opts = gix::merge::commit::Options::from(tree_opts)
            .with_allow_missing_merge_base(false);

        let labels = gix::merge::blob::builtin_driver::text::Labels {
            ancestor: Some("base".into()),
            current: Some("main".into()),
            other: Some(req.branch_name.as_str().into()),
        };

        let mut outcome = repo
            .merge_commits(current_main_oid, current_branch_oid, labels, merge_opts)
            .map_err(|err| map_merge_error("执行 ODB 三方合并失败", err))?;

        if outcome
            .tree_merge
            .has_unresolved_conflicts(TreatAsUnresolved::git())
        {
            let conflicts = collect_unresolved_conflict_paths(&outcome.tree_merge.conflicts)?;
            return Err(LedgerError::MergeConflict(conflicts));
        }

        let merged_tree_id = outcome
            .tree_merge
            .tree
            .write()
            .map_err(|err| LedgerError::git("落盘合并树对象失败", err))?
            .detach();

        let sig_owned = default_actor_signature(Utc::now().timestamp());
        let mut time_buf = gix::date::parse::TimeBuf::default();
        let sig = sig_owned.to_ref(&mut time_buf);

        // Hard-coded dual-parent merge commit: parents = [current_main_oid, current_branch_oid].
        let merge_commit_oid = repo
            .new_commit_as(
                sig,
                sig,
                commit_message,
                merged_tree_id,
                [current_main_oid, current_branch_oid],
            )
            .map_err(|err| LedgerError::git("创建双父过账提交失败", err))?
            .id;

        let main_full = FullName::try_from(MAIN_REF_NAME)
            .map_err(|e| LedgerError::InvalidRefName(format!("main 引用名非法: {e}")))?;
        let reflog_subject = req.subject.lines().next().unwrap_or("confirm-and-merge");
        let main_edit = RefEdit::update(
            main_full,
            merge_commit_oid,
            PreviousValue::MustExistAndMatch(Target::Object(current_main_oid)),
            format!("confirm-and-merge ({}): {reflog_subject}", req.kind),
        );

        repo.edit_references_as([main_edit], Some(sig))
            .map_err(|err| map_gix_ref_error("原子推进 main 主账本", MAIN_REF_NAME, &self.git_dir, err))?;

        // Persist lastKnownMain monotonically.
        let _ = write_last_known_main(&mut repo, merge_commit_oid);

        let mut branch_deleted = false;
        if req.delete_branch {
            let delete_edit = RefEdit::delete(
                branch_ref,
                PreviousValue::MustExistAndMatch(Target::Object(current_branch_oid)),
            );
            repo.edit_references_as([delete_edit], Some(sig))
                .map_err(|err| map_gix_ref_error("删除已合入工作分支", &branch_ref_str, &self.git_dir, err))?;
            remove_proposal_draft_if_exists(&self.git_dir, &req.branch_name);
            branch_deleted = true;
        }

        Ok(ConfirmMergeOutcome {
            merge_commit_oid: merge_commit_oid.to_string(),
            previous_main_oid: current_main_oid.to_string(),
            merged_branch_oid: current_branch_oid.to_string(),
            branch_deleted,
            report: effective_report,
        })
    }
}

pub(crate) fn resolve_ref_oid(
    repo: &gix::Repository,
    ref_name: &str,
) -> Result<gix::ObjectId, LedgerError> {
    let mut r = repo
        .try_find_reference(ref_name)
        .map_err(|err| LedgerError::git(format!("查找引用 '{ref_name}' 失败"), err))?
        .ok_or_else(|| LedgerError::RefNotFound(ref_name.to_string()))?;
    let oid = r
        .peel_to_id()
        .map_err(|err| LedgerError::git(format!("解析引用 '{ref_name}' 失败"), err))?
        .detach();
    Ok(oid)
}

/// Verify that when `kind == ClinicalKind::Correction`, `corrects_commit` exists AND lies
/// strictly on `main`'s first-parent chain (never matching a side-branch 2nd-parent commit).
pub(crate) fn validate_correction_ancestry(
    repo: &gix::Repository,
    main_oid: gix::ObjectId,
    kind: ClinicalKind,
    corrects_commit: Option<&str>,
) -> Result<(), LedgerError> {
    match (kind, corrects_commit) {
        (ClinicalKind::Correction, None) => Err(LedgerError::InvalidTrailer(
            "correction 红字冲正必须指定 Corrects-Commit".into(),
        )),
        (ClinicalKind::Correction, Some(hex)) => {
            let target_oid = gix::ObjectId::from_hex(hex.trim().as_bytes()).map_err(|e| {
                LedgerError::InvalidTrailer(format!(
                    "Corrects-Commit '{hex}' 不是合法提交 SHA: {e}"
                ))
            })?;
            if !is_on_first_parent_chain(repo, main_oid, target_oid)? {
                return Err(LedgerError::InvalidCorrectionTarget(format!(
                    "被冲正提交 {target_oid} 不在 main 主账本第一父链上（严禁指向工作分支草稿或无关提交）"
                )));
            }
            Ok(())
        }
        (_, Some(_)) => Err(LedgerError::InvalidTrailer(format!(
            "仅 correction 红字冲正过账允许填写 Corrects-Commit（当前为 {kind}）"
        ))),
        (_, None) => Ok(()),
    }
}

/// Walk strictly along first-parent pointers (`parents().next()`) starting at `head`.
pub(crate) fn is_on_first_parent_chain(
    repo: &gix::Repository,
    head: gix::ObjectId,
    target: gix::ObjectId,
) -> Result<bool, LedgerError> {
    let mut cursor = Some(head);
    while let Some(oid) = cursor {
        if oid == target {
            return Ok(true);
        }
        let commit = repo
            .find_commit(oid)
            .map_err(|err| LedgerError::git("遍历 main 第一父链失败", err))?;
        cursor = commit.parent_ids().next().map(|id| id.detach());
    }
    Ok(false)
}

fn collect_unresolved_conflict_paths(
    conflicts: &[gix::merge::tree::Conflict],
) -> Result<Vec<String>, LedgerError> {
    let mut paths = BTreeSet::new();
    for conflict in conflicts {
        if !conflict.is_unresolved(TreatAsUnresolved::git()) {
            continue;
        }
        let (ours, theirs) = conflict.changes_in_resolution();
        for change in [ours, theirs] {
            let raw = change.location();
            if !raw.is_empty() {
                paths.insert(raw.to_str_lossy().into_owned());
            }
        }
    }
    Ok(paths.into_iter().collect())
}

pub(crate) fn compute_tree_diffs(
    repo: &gix::Repository,
    old_tree: &gix::Tree<'_>,
    new_tree: &gix::Tree<'_>,
) -> Result<Vec<FileDiffEntry>, LedgerError> {
    let changes = repo
        .diff_tree_to_tree(Some(old_tree), Some(new_tree), None)
        .map_err(|err| LedgerError::git("计算树差异失败", err))?;

    let mut resource_cache = repo
        .diff_resource_cache_for_tree_diff()
        .map_err(|err| LedgerError::git("初始化 blob diff 资源缓存失败", err))?;

    let mut entries = Vec::new();
    for detached in changes {
        let entry = match &detached {
            ChangeDetached::Addition {
                location,
                entry_mode,
                ..
            } => {
                if entry_mode.is_tree() {
                    continue;
                }
                let path = location.to_str_lossy().into_owned();
                let (is_binary, unified_diff) =
                    render_blob_diff(repo, &mut resource_cache, &detached)?;
                FileDiffEntry {
                    path,
                    old_path: None,
                    kind: DiffChangeKind::Added,
                    is_binary,
                    unified_diff,
                }
            }
            ChangeDetached::Deletion {
                location,
                entry_mode,
                ..
            } => {
                if entry_mode.is_tree() {
                    continue;
                }
                let path = location.to_str_lossy().into_owned();
                let (is_binary, unified_diff) =
                    render_blob_diff(repo, &mut resource_cache, &detached)?;
                FileDiffEntry {
                    path,
                    old_path: None,
                    kind: DiffChangeKind::Deleted,
                    is_binary,
                    unified_diff,
                }
            }
            ChangeDetached::Modification {
                location,
                entry_mode,
                ..
            } => {
                if entry_mode.is_tree() {
                    continue;
                }
                let path = location.to_str_lossy().into_owned();
                let (is_binary, unified_diff) =
                    render_blob_diff(repo, &mut resource_cache, &detached)?;
                FileDiffEntry {
                    path,
                    old_path: None,
                    kind: DiffChangeKind::Modified,
                    is_binary,
                    unified_diff,
                }
            }
            ChangeDetached::Rewrite {
                source_location,
                location,
                entry_mode,
                ..
            } => {
                if entry_mode.is_tree() {
                    continue;
                }
                let old_path = source_location.to_str_lossy().into_owned();
                let path = location.to_str_lossy().into_owned();
                let (is_binary, unified_diff) =
                    render_blob_diff(repo, &mut resource_cache, &detached)?;
                FileDiffEntry {
                    path,
                    old_path: Some(old_path),
                    kind: DiffChangeKind::Renamed,
                    is_binary,
                    unified_diff,
                }
            }
        };
        entries.push(entry);
    }
    Ok(entries)
}

fn render_blob_diff(
    repo: &gix::Repository,
    resource_cache: &mut gix::diff::blob::Platform,
    detached: &ChangeDetached,
) -> Result<(bool, Option<String>), LedgerError> {
    use gix::object::blob::diff::lines::Change as LineChange;

    let attached = detached.attach(repo, repo);
    let mut platform = attached
        .diff(resource_cache)
        .map_err(|err| LedgerError::git("准备行级 diff 失败", err))?;

    let mut out = String::new();
    let prep = platform
        .lines(|hunk| {
            match hunk {
                LineChange::Addition { lines } => {
                    for line in lines {
                        out.push('+');
                        out.push_str(&line.to_str_lossy());
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                }
                LineChange::Deletion { lines } => {
                    for line in lines {
                        out.push('-');
                        out.push_str(&line.to_str_lossy());
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                }
                LineChange::Modification {
                    lines_before,
                    lines_after,
                } => {
                    for line in lines_before {
                        out.push('-');
                        out.push_str(&line.to_str_lossy());
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                    for line in lines_after {
                        out.push('+');
                        out.push_str(&line.to_str_lossy());
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                }
            }
            Ok::<_, gix::Error>(())
        })
        .map_err(|err| LedgerError::git("计算文本行级 diff 失败", err))?;

    let is_binary = matches!(
        prep.operation,
        gix::diff::blob::platform::prepare_diff::Operation::SourceOrDestinationIsBinary
    );
    if is_binary {
        Ok((true, None))
    } else if out.is_empty() {
        Ok((false, None))
    } else {
        Ok((false, Some(out)))
    }
}

fn map_merge_error(context: &str, err: gix::Error) -> LedgerError {
    let msg = format!("{err:#}");
    let lower = msg.to_ascii_lowercase();
    if lower.contains("no common ancestor")
        || lower.contains("merge-base")
        || lower.contains("no merge base")
        || lower.contains("unrelated")
    {
        LedgerError::MissingMergeBase(format!("{context}: 缺少共同祖先（拒绝合入无关分支）: {msg}"))
    } else {
        LedgerError::git(context, err)
    }
}
