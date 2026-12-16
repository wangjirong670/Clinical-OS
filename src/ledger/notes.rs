use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use super::verify_model::VerifyReport;
use super::LedgerError;

pub const CLINICAL_VERIFY_NOTES_REF: &str = "refs/notes/clinical-verify";

static REPO_NOTE_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

fn repo_note_lock(git_dir: &Path) -> Arc<Mutex<()>> {
    let key = dunce::canonicalize(git_dir).unwrap_or_else(|_| git_dir.to_path_buf());
    let map_mutex = REPO_NOTE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map_mutex.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Write or replace the authoritative `VerifyReport` attached to `commit_oid` under
/// `refs/notes/clinical-verify`.
///
/// Uses a short-lived `gix::note::Platform` (never cached across requests) and a
/// per-repository process-wide mutex so concurrent writes to different commits never
/// collide on the shared `refs/notes/clinical-verify` CAS tip.
pub fn write_verify_note(
    repo: &gix::Repository,
    commit_oid: gix::ObjectId,
    report: &VerifyReport,
) -> Result<(), LedgerError> {
    let lock = repo_note_lock(repo.git_dir());
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());

    let json_bytes = serde_json::to_vec_pretty(report)
        .map_err(|e| LedgerError::Serialization(format!("序列化 VerifyReport 失败: {e}")))?;

    let notes_ref = gix::refs::FullName::try_from(CLINICAL_VERIFY_NOTES_REF)
        .map_err(|e| LedgerError::InvalidRefName(format!("notes 引用名非法: {e}")))?;

    let mut notes = repo
        .notes()
        .map_err(|err| LedgerError::git("打开 gix::note::Platform 失败", err))?
        .with_commit_message(format!("clinical-verify: {commit_oid}"));

    notes
        .replace_at_ref(notes_ref.as_ref(), commit_oid, json_bytes)
        .map_err(|err| {
            super::map_gix_ref_error(
                "写入 refs/notes/clinical-verify",
                CLINICAL_VERIFY_NOTES_REF,
                repo.git_dir(),
                err,
            )
        })?;
    Ok(())
}

/// Read the `VerifyReport` attached to `commit_oid` from `refs/notes/clinical-verify`
/// using a fresh short-lived `gix::note::Platform`.
pub fn read_verify_note(
    repo: &gix::Repository,
    commit_oid: gix::ObjectId,
) -> Result<Option<VerifyReport>, LedgerError> {
    let mut notes = repo
        .notes()
        .map_err(|err| LedgerError::git("打开 gix::note::Platform 失败", err))?
        .with_refs([CLINICAL_VERIFY_NOTES_REF])
        .map_err(|err| LedgerError::git("选择 refs/notes/clinical-verify 失败", err))?;

    let found = notes
        .get(commit_oid)
        .map_err(|err| LedgerError::git(format!("读取提交 {commit_oid} 的校验 note 失败"), err))?;

    let Some(note) = found.first() else {
        return Ok(None);
    };

    let report: VerifyReport = serde_json::from_slice(&note.blob.data).map_err(|e| {
        LedgerError::Serialization(format!(
            "解析提交 {commit_oid} 的校验 note JSON 失败: {e}"
        ))
    })?;
    Ok(Some(report))
}
