use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{SecondsFormat, Utc};
use gix::bstr::ByteSlice;
use gix::refs::transaction::{PreviousValue, RefEdit};
use gix::refs::{FullName, Target};
use serde::{Deserialize, Serialize};

use super::trailers::ClinicalKind;
use super::verify_model::CheckSpec;
use super::{default_actor_signature, map_gix_ref_error, LedgerError};

/// An edit operation on a working branch tree (pure ODB, never touches disk worktree).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchFileOp {
    Upsert { path: String, content: Vec<u8> },
    Delete { path: String },
}

/// Optional merge-proposal draft drafted on a working branch and stored outside
/// the business file tree (under `.git/clinical-proposals/`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeProposalDraft {
    pub kind: ClinicalKind,
    pub occurred_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrects_commit: Option<String>,
    pub summary: String,
    /// Branch HEAD Commit OID at the time this proposal/claims snapshot was declared.
    #[serde(default)]
    pub declared_at_head: String,
    /// Pure-value snapshot of the objective claims the current record depends on.
    #[serde(default)]
    pub claims: Vec<CheckSpec>,
    pub updated_at: String,
}

/// Summary of a file entry inside a branch or main tree (raw UTF-8 path, never octal-escaped).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeFileEntry {
    pub path: String,
    pub blob_oid: String,
}

/// Type-level isolation handle for non-`main` working branches.
///
/// By construction, a `BranchHandle` can ONLY target `refs/heads/<name>` where
/// `<name> != "main"` and cannot mutate `refs/heads/main`.
#[derive(Clone)]
pub struct BranchHandle {
    repo: Arc<gix::ThreadSafeRepository>,
    git_dir: PathBuf,
    branch_name: String,
    full_ref_name: FullName,
}

impl std::fmt::Debug for BranchHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BranchHandle")
            .field("branch_name", &self.branch_name)
            .field("full_ref_name", &self.full_ref_name)
            .finish()
    }
}

impl BranchHandle {
    /// Construct a `BranchHandle` for an existing non-`main` branch.
    pub(crate) fn open_existing(
        repo: Arc<gix::ThreadSafeRepository>,
        git_dir: PathBuf,
        branch_name: &str,
    ) -> Result<Self, LedgerError> {
        let full_ref_name = validate_working_branch_name(branch_name)?;
        let local = repo.to_thread_local();
        let existing = local
            .try_find_reference(full_ref_name.as_ref())
            .map_err(|err| LedgerError::git("查询工作分支引用失败", err))?;
        if existing.is_none() {
            return Err(LedgerError::BranchNotFound(branch_name.to_string()));
        }

        Ok(Self {
            repo,
            git_dir,
            branch_name: branch_name.to_string(),
            full_ref_name,
        })
    }

    pub fn branch_name(&self) -> &str {
        &self.branch_name
    }

    pub fn full_ref_name(&self) -> &FullName {
        &self.full_ref_name
    }

    /// Resolve the current commit OID at `refs/heads/<branch_name>`.
    pub fn head_oid(&self) -> Result<gix::ObjectId, LedgerError> {
        let repo = self.repo.to_thread_local();
        let mut r = repo
            .try_find_reference(self.full_ref_name.as_ref())
            .map_err(|err| LedgerError::git("查询工作分支 HEAD 失败", err))?
            .ok_or_else(|| LedgerError::BranchNotFound(self.branch_name.clone()))?;
        let id = r
            .peel_to_id()
            .map_err(|err| LedgerError::git("解析工作分支目标提交失败", err))?
            .detach();
        Ok(id)
    }

    /// List all files in the branch's current tree as raw UTF-8 paths (no `gix-quote` octal escaping).
    pub fn list_files(&self) -> Result<Vec<TreeFileEntry>, LedgerError> {
        let head = self.head_oid()?;
        let repo = self.repo.to_thread_local();
        collect_commit_files(&repo, head)
    }

    /// Read a UTF-8 or binary file from the branch's current tree.
    pub fn read_file(&self, rel_path: &str) -> Result<Option<Vec<u8>>, LedgerError> {
        let clean = validate_repo_relative_path(rel_path)?;
        let head = self.head_oid()?;
        let repo = self.repo.to_thread_local();
        read_blob_from_commit(&repo, head, &clean)
    }

    /// Commit pure-ODB tree edits onto this working branch using `new_commit_as` +
    /// `edit_references_as(PreviousValue::MustExistAndMatch(expected_branch_oid))`.
    ///
    /// NEVER uses `repo.commit_as`.
    pub fn commit_changes(
        &self,
        expected_branch_oid: gix::ObjectId,
        ops: &[BranchFileOp],
        commit_message: &str,
    ) -> Result<gix::ObjectId, LedgerError> {
        if ops.is_empty() {
            return Err(LedgerError::InvalidPath(
                "分支提交至少需要包含一项文件变更".into(),
            ));
        }
        let msg = commit_message.trim();
        if msg.is_empty() {
            return Err(LedgerError::InvalidTrailer("分支提交说明不能为空".into()));
        }

        let repo = self.repo.to_thread_local();
        let commit = repo
            .find_commit(expected_branch_oid)
            .map_err(|err| LedgerError::git("读取分支父提交失败", err))?;
        let base_tree_id = commit
            .tree_id()
            .map_err(|err| LedgerError::git("读取分支父提交树失败", err))?
            .detach();

        let existing_files = collect_commit_files(&repo, expected_branch_oid)?;
        let mut projected_paths: BTreeSet<String> =
            existing_files.into_iter().map(|e| e.path).collect();

        let mut normalized_ops = Vec::with_capacity(ops.len());
        for op in ops {
            match op {
                BranchFileOp::Delete { path } => {
                    let clean = validate_repo_relative_path(path)?;
                    projected_paths.remove(&clean);
                    normalized_ops.push(BranchFileOp::Delete { path: clean });
                }
                BranchFileOp::Upsert { path, content } => {
                    let clean = validate_repo_relative_path(path)?;
                    normalized_ops.push(BranchFileOp::Upsert {
                        path: clean,
                        content: content.clone(),
                    });
                }
            }
        }

        for op in &normalized_ops {
            if let BranchFileOp::Upsert { path, .. } = op {
                check_case_insensitive_collision(&projected_paths, path)?;
                projected_paths.insert(path.clone());
            }
        }

        let mut editor = repo
            .edit_tree(base_tree_id)
            .map_err(|err| LedgerError::git("初始化 ODB tree editor 失败", err))?;

        for op in &normalized_ops {
            match op {
                BranchFileOp::Upsert { path, content } => {
                    let blob_id = repo
                        .write_blob(content)
                        .map_err(|err| LedgerError::git("写入 blob 对象失败", err))?
                        .detach();
                    editor
                        .upsert(path.as_str(), gix::objs::tree::EntryKind::Blob, blob_id)
                        .map_err(|err| LedgerError::git("更新 tree 条目失败", err))?;
                }
                BranchFileOp::Delete { path } => {
                    editor
                        .remove(path.as_str())
                        .map_err(|err| LedgerError::git("移除 tree 条目失败", err))?;
                }
            }
        }

        let new_tree_id = editor
            .write()
            .map_err(|err| LedgerError::git("写入新 tree 对象失败", err))?
            .detach();

        let now_secs = Utc::now().timestamp();
        let sig_owned = default_actor_signature(now_secs);
        let mut time_buf = gix::date::parse::TimeBuf::default();
        let sig = sig_owned.to_ref(&mut time_buf);

        let new_commit = repo
            .new_commit_as(sig, sig, msg, new_tree_id, [expected_branch_oid])
            .map_err(|err| LedgerError::git("在 ODB 中创建分支提交失败", err))?;
        let new_commit_id = new_commit.id;

        let summary = msg.lines().next().unwrap_or("branch update");
        let edit = RefEdit::update(
            self.full_ref_name.clone(),
            new_commit_id,
            PreviousValue::MustExistAndMatch(Target::Object(expected_branch_oid)),
            format!("branch-commit: {summary}"),
        );

        repo.edit_references_as([edit], Some(sig))
            .map_err(|err| {
                map_gix_ref_error(
                    "推进工作分支引用",
                    self.full_ref_name.as_bstr().to_str_lossy().as_ref(),
                    &self.git_dir,
                    err,
                )
            })?;

        Ok(new_commit_id)
    }

    /// Convenience helper to write/update a single file on the working branch.
    pub fn write_file(
        &self,
        expected_branch_oid: gix::ObjectId,
        rel_path: &str,
        content: impl AsRef<[u8]>,
        commit_message: &str,
    ) -> Result<gix::ObjectId, LedgerError> {
        self.commit_changes(
            expected_branch_oid,
            &[BranchFileOp::Upsert {
                path: rel_path.to_string(),
                content: content.as_ref().to_vec(),
            }],
            commit_message,
        )
    }

    /// Convenience helper to delete a single file on the working branch.
    pub fn delete_file(
        &self,
        expected_branch_oid: gix::ObjectId,
        rel_path: &str,
        commit_message: &str,
    ) -> Result<gix::ObjectId, LedgerError> {
        self.commit_changes(
            expected_branch_oid,
            &[BranchFileOp::Delete {
                path: rel_path.to_string(),
            }],
            commit_message,
        )
    }

    /// Save or update the merge-proposal draft metadata outside the business file tree.
    pub fn save_merge_proposal_draft(
        &self,
        kind: ClinicalKind,
        occurred_at: impl Into<String>,
        corrects_commit: Option<String>,
        summary: impl Into<String>,
        declared_at_head: impl Into<String>,
        claims: Vec<CheckSpec>,
    ) -> Result<MergeProposalDraft, LedgerError> {
        let draft = MergeProposalDraft {
            kind,
            occurred_at: occurred_at.into(),
            corrects_commit,
            summary: summary.into(),
            declared_at_head: declared_at_head.into(),
            claims,
            updated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        };
        let path = proposal_draft_path(&self.git_dir, &self.branch_name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                LedgerError::Io(format!("创建合并提案元数据目录失败: {e}"))
            })?;
        }
        let json = serde_json::to_vec_pretty(&draft)
            .map_err(|e| LedgerError::Serialization(format!("序列化合并提案草稿失败: {e}")))?;
        std::fs::write(&path, json).map_err(|e| {
            LedgerError::Io(format!(
                "写入合并提案草稿 '{}' 失败: {e}",
                path.display()
            ))
        })?;
        Ok(draft)
    }

    /// Load the optional merge-proposal draft metadata for this working branch.
    pub fn load_merge_proposal_draft(&self) -> Result<Option<MergeProposalDraft>, LedgerError> {
        load_merge_proposal_draft_for_branch(&self.git_dir, &self.branch_name)
    }
}

/// Read the optional merge-proposal draft stored outside the business file tree.
pub(crate) fn load_merge_proposal_draft_for_branch(
    git_dir: &Path,
    branch_name: &str,
) -> Result<Option<MergeProposalDraft>, LedgerError> {
    let path = proposal_draft_path(git_dir, branch_name);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let draft: MergeProposalDraft = serde_json::from_slice(&bytes).map_err(|e| {
                LedgerError::Serialization(format!("解析合并提案草稿 JSON 失败: {e}"))
            })?;
            Ok(Some(draft))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(LedgerError::Io(format!(
            "读取合并提案草稿 '{}' 失败: {err}",
            path.display()
        ))),
    }
}

pub(crate) fn proposal_draft_path(git_dir: &Path, branch_name: &str) -> PathBuf {
    let hex_name: String = branch_name
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    git_dir
        .join("clinical-proposals")
        .join(format!("{hex_name}.json"))
}

pub(crate) fn remove_proposal_draft_if_exists(git_dir: &Path, branch_name: &str) {
    let path = proposal_draft_path(git_dir, branch_name);
    let _ = std::fs::remove_file(path);
}

/// Validate a non-`main` working branch name and return `refs/heads/<name>`.
pub fn validate_working_branch_name(name: &str) -> Result<FullName, LedgerError> {
    if name.is_empty() {
        return Err(LedgerError::InvalidRefName("分支名不能为空".into()));
    }
    if name.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(LedgerError::InvalidRefName(format!(
            "分支名 '{name}' 不能包含空白或控制字符"
        )));
    }
    if name == "main" || name == "refs/heads/main" {
        return Err(LedgerError::ProtectedMainBranch(
            "禁止操作 main 主账本分支（仅人类经 MainGate 可写入 main）".into(),
        ));
    }
    if name.eq_ignore_ascii_case("HEAD") || name.starts_with("refs/") {
        return Err(LedgerError::InvalidRefName(format!(
            "非法工作分支名 '{name}'（禁止使用 HEAD 或完整 refs/ 前缀）"
        )));
    }
    if name.contains("..") || name.starts_with('/') || name.ends_with('/') || name.contains("//") {
        return Err(LedgerError::InvalidRefName(format!(
            "非法工作分支名 '{name}'"
        )));
    }

    let full_str = format!("refs/heads/{name}");
    let full = FullName::try_from(full_str.clone())
        .map_err(|e| LedgerError::InvalidRefName(format!("分支名 '{name}' 非法: {e}")))?;
    gix::validate::reference::branch_name(full.as_bstr())
        .map_err(|e| LedgerError::InvalidRefName(format!("分支名 '{name}' 未通过 Git 规范校验: {e}")))?;

    if full.as_bstr() == "refs/heads/main" {
        return Err(LedgerError::ProtectedMainBranch(
            "禁止操作 main 主账本分支".into(),
        ));
    }
    Ok(full)
}

/// Validate a repository-relative file path (must be valid UTF-8, clean `/`-separated, no traversal).
pub fn validate_repo_relative_path(path: &str) -> Result<String, LedgerError> {
    if path.is_empty() {
        return Err(LedgerError::InvalidPath("文件路径不能为空".into()));
    }
    if path.contains('\\') {
        return Err(LedgerError::InvalidPath(format!(
            "路径 '{path}' 必须使用 '/' 作为分隔符"
        )));
    }
    if path.starts_with('/') || path.ends_with('/') || path.contains("//") {
        return Err(LedgerError::InvalidPath(format!(
            "路径 '{path}' 不能以 '/' 开头/结尾或包含连续 '//'"
        )));
    }
    if path.chars().any(|c| c.is_control()) {
        return Err(LedgerError::InvalidPath(format!(
            "路径 '{path}' 包含非法控制字符"
        )));
    }

    let mut clean_parts = Vec::new();
    for seg in path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(LedgerError::InvalidPath(format!(
                "路径 '{path}' 包含非法路径段 '{seg}'"
            )));
        }
        if seg.eq_ignore_ascii_case(".git") {
            return Err(LedgerError::InvalidPath(format!(
                "路径 '{path}' 禁止访问或写入 .git 目录"
            )));
        }
        if seg.ends_with(' ') || seg.ends_with('.') {
            return Err(LedgerError::InvalidPath(format!(
                "路径段 '{seg}' 不能以空格或 '.' 结尾（Windows 兼容保护）"
            )));
        }
        if seg.chars().any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*')) {
            return Err(LedgerError::InvalidPath(format!(
                "路径段 '{seg}' 包含 Windows 非法文件名字符"
            )));
        }
        clean_parts.push(seg);
    }

    Ok(clean_parts.join("/"))
}

/// Detect case-insensitive path collisions (e.g. `Case.md` vs `case.md` or file/directory clash)
/// before writing to ODB so Windows/macOS checkouts never silently overwrite files.
pub fn check_case_insensitive_collision(
    existing_paths: &BTreeSet<String>,
    candidate: &str,
) -> Result<(), LedgerError> {
    let candidate_lower = candidate.to_lowercase();
    let candidate_prefix = format!("{candidate_lower}/");

    let mut lower_to_raw: BTreeMap<String, &str> = BTreeMap::new();
    for existing in existing_paths {
        let ex_lower = existing.to_lowercase();
        if ex_lower == candidate_lower && existing != candidate {
            return Err(LedgerError::CaseCollision {
                candidate: candidate.to_string(),
                existing: existing.clone(),
            });
        }
        if ex_lower.starts_with(&candidate_prefix) && existing != candidate {
            return Err(LedgerError::CaseCollision {
                candidate: candidate.to_string(),
                existing: existing.clone(),
            });
        }
        lower_to_raw.insert(ex_lower, existing.as_str());
    }

    let mut prefix = String::new();
    let parts: Vec<&str> = candidate.split('/').collect();
    for (idx, part) in parts.iter().enumerate() {
        if idx + 1 == parts.len() {
            break;
        }
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(&part.to_lowercase());
        if let Some(existing) = lower_to_raw.get(&prefix) {
            return Err(LedgerError::CaseCollision {
                candidate: candidate.to_string(),
                existing: (*existing).to_string(),
            });
        }
    }

    Ok(())
}

pub(crate) fn collect_commit_files(
    repo: &gix::Repository,
    commit_oid: gix::ObjectId,
) -> Result<Vec<TreeFileEntry>, LedgerError> {
    let commit = repo
        .find_commit(commit_oid)
        .map_err(|err| LedgerError::git("读取提交失败", err))?;
    let tree = commit
        .tree()
        .map_err(|err| LedgerError::git("读取提交树失败", err))?;
    let entries = tree
        .traverse()
        .breadthfirst
        .files()
        .map_err(|err| LedgerError::git("遍历树文件失败", err))?;

    let mut files = Vec::new();
    for entry in entries {
        if entry.mode.is_tree() {
            continue;
        }
        let path = entry
            .filepath
            .to_str()
            .map_err(|_| {
                LedgerError::InvalidPath(format!(
                    "树内存在非 UTF-8 路径字节（已拒绝，不作八进制转义）: {:?}",
                    entry.filepath
                ))
            })?
            .to_string();
        files.push(TreeFileEntry {
            path,
            blob_oid: entry.oid.to_string(),
        });
    }
    Ok(files)
}

pub(crate) fn read_blob_from_commit(
    repo: &gix::Repository,
    commit_oid: gix::ObjectId,
    clean_path: &str,
) -> Result<Option<Vec<u8>>, LedgerError> {
    let commit = repo
        .find_commit(commit_oid)
        .map_err(|err| LedgerError::git("读取提交失败", err))?;
    let tree = commit
        .tree()
        .map_err(|err| LedgerError::git("读取提交树失败", err))?;
    let Some(entry) = tree
        .lookup_entry_by_path(clean_path)
        .map_err(|err| LedgerError::git("查找树内文件失败", err))?
    else {
        return Ok(None);
    };
    let obj = entry
        .object()
        .map_err(|err| LedgerError::git("读取文件对象失败", err))?;
    if !obj.kind.is_blob() {
        return Err(LedgerError::InvalidPath(format!(
            "路径 '{clean_path}' 不是普通文件（blob）"
        )));
    }
    Ok(Some(obj.data.clone()))
}
