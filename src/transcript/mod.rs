use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::warn;

use crate::ledger::{CaseId, ConfirmMergeOutcome};
use crate::protocol::AttachmentRef;

/// Maximum single JSONL line size during recovery (4 MiB) to prevent OOM on corrupt/unterminated lines.
pub const MAX_RECORD_BYTES: usize = 4 * 1024 * 1024;

/// Normalize a branch into a deterministic, filesystem-safe scope bucket.
/// `None` (read-only main view) and `Some("main")` share the `_main` bucket;
/// every working branch gets its own hex-encoded bucket.
pub fn branch_scope(branch: Option<&str>) -> String {
    match branch.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("main") => "_main".to_string(),
        Some(name) => format!(
            "branch-{}",
            name.as_bytes().iter().map(|b| format!("{b:02x}")).collect::<String>()
        ),
    }
}

static FILE_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

fn session_file_lock(path: &Path) -> Arc<Mutex<()>> {
    let key = path
        .parent()
        .and_then(|p| dunce::canonicalize(p).ok())
        .map(|p| match path.file_name() {
            Some(name) => p.join(name),
            None => p,
        })
        .unwrap_or_else(|| path.to_path_buf());
    let map_mutex = FILE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map_mutex.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

#[derive(Debug, Error)]
pub enum TranscriptError {
    #[error("非法的会话 ID '{0}'")]
    InvalidSessionId(String),

    #[error("会话日志 IO 错误：{0}")]
    Io(String),

    #[error("会话日志序列化错误：{0}")]
    Serialization(String),
}

/// Single JSONL record in `<data_dir>/transcripts/<case_id_or_scratch>/<branch_scope>/<session_id>.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranscriptRecord {
    SessionMeta {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        case_id: Option<String>,
        created_at: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    UserMsg {
        content: String,
        timestamp: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<AttachmentRef>,
    },
    AssistantTurn {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<serde_json::Value>,
        timestamp: String,
    },
    ToolResult {
        call_id: String,
        tool_name: String,
        content: String,
        is_error: bool,
        timestamp: String,
    },
    MergeEvent {
        branch: String,
        outcome: ConfirmMergeOutcome,
        timestamp: String,
    },
    CompactionEvent {
        epoch: u64,
        folded_messages: usize,
        kept_messages: usize,
        auto: bool,
        summary: String,
        timestamp: String,
    },
}

/// Result of crash-tolerant JSONL recovery.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedTranscript {
    pub records: Vec<TranscriptRecord>,
    pub parse_errors: usize,
}

/// Out-of-repo append-only JSONL transcript store indexed by stable `CaseId` (or `scratch/`)
/// and physical branch scope.
#[derive(Debug, Clone)]
pub struct TranscriptStore {
    data_dir: PathBuf,
}

impl TranscriptStore {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Resolve `<data_dir>/transcripts/<case_id_or_scratch>/<branch_scope>/<session_id>.jsonl`.
    pub fn session_path(
        &self,
        case_id: Option<CaseId>,
        branch: Option<&str>,
        session_id: &str,
    ) -> Result<PathBuf, TranscriptError> {
        validate_session_id(session_id)?;
        let bucket = match case_id {
            Some(id) => id.as_hyphenated_string(),
            None => "scratch".to_string(),
        };
        Ok(self
            .data_dir
            .join("transcripts")
            .join(bucket)
            .join(branch_scope(branch))
            .join(format!("{session_id}.jsonl")))
    }

    /// Append one record atomically under the per-session mutex, repairing any
    /// crash-truncated trailing half-line (`!= b'\n'`) before writing.
    pub fn append(
        &self,
        case_id: Option<CaseId>,
        branch: Option<&str>,
        session_id: &str,
        record: &TranscriptRecord,
    ) -> Result<(), TranscriptError> {
        self.append_with_sync(case_id, branch, session_id, record, false)
    }

    /// Append one record and call `sync_data()` (for turn-end and merge milestones).
    pub fn append_and_sync(
        &self,
        case_id: Option<CaseId>,
        branch: Option<&str>,
        session_id: &str,
        record: &TranscriptRecord,
    ) -> Result<(), TranscriptError> {
        self.append_with_sync(case_id, branch, session_id, record, true)
    }

    fn append_with_sync(
        &self,
        case_id: Option<CaseId>,
        branch: Option<&str>,
        session_id: &str,
        record: &TranscriptRecord,
        sync: bool,
    ) -> Result<(), TranscriptError> {
        let path = self.session_path(case_id, branch, session_id)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                TranscriptError::Io(format!("创建会话日志目录 '{}' 失败: {e}", parent.display()))
            })?;
        }

        let mut line = serde_json::to_vec(record)
            .map_err(|e| TranscriptError::Serialization(format!("序列化会话记录失败: {e}")))?;
        line.push(b'\n');

        let lock = session_file_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());

        ensure_newline_terminated_if_nonempty(&path)?;

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| {
                TranscriptError::Io(format!("打开会话日志 '{}' 追加失败: {e}", path.display()))
            })?;

        file.write_all(&line).map_err(|e| {
            TranscriptError::Io(format!("写入会话日志 '{}' 失败: {e}", path.display()))
        })?;
        file.flush().map_err(|e| {
            TranscriptError::Io(format!("刷新会话日志 '{}' 失败: {e}", path.display()))
        })?;
        if sync {
            file.sync_data().map_err(|e| {
                TranscriptError::Io(format!("落盘 sync_data '{}' 失败: {e}", path.display()))
            })?;
        }
        Ok(())
    }

    /// Call `sync_data()` on an existing session file (if present).
    pub fn sync_session(
        &self,
        case_id: Option<CaseId>,
        branch: Option<&str>,
        session_id: &str,
    ) -> Result<(), TranscriptError> {
        let path = self.session_path(case_id, branch, session_id)?;
        let lock = session_file_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !path.exists() {
            return Ok(());
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| {
                TranscriptError::Io(format!("打开会话日志 '{}' 同步失败: {e}", path.display()))
            })?;
        file.sync_data().map_err(|e| {
            TranscriptError::Io(format!("sync_data '{}' 失败: {e}", path.display()))
        })?;
        Ok(())
    }

    /// Tolerantly load all valid records from a session JSONL file, skipping malformed or
    /// oversized (`> MAX_RECORD_BYTES`) lines and returning `parse_errors` count.
    pub fn load_session(
        &self,
        case_id: Option<CaseId>,
        branch: Option<&str>,
        session_id: &str,
    ) -> Result<LoadedTranscript, TranscriptError> {
        let path = self.session_path(case_id, branch, session_id)?;
        load_jsonl_file_bounded(&path, MAX_RECORD_BYTES)
    }

    /// Delete one session JSONL file under the per-session mutex.
    /// Returns `Ok(true)` if removed, or `Ok(false)` if the file did not exist.
    pub fn delete_session(
        &self,
        case_id: Option<CaseId>,
        branch: Option<&str>,
        session_id: &str,
    ) -> Result<bool, TranscriptError> {
        let path = self.session_path(case_id, branch, session_id)?;
        let lock = session_file_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(TranscriptError::Io(format!(
                "删除会话日志 '{}' 失败: {e}",
                path.display()
            ))),
        }
    }

    /// List all session IDs stored under a case (or `scratch/`) and branch scope.
    pub fn list_sessions(&self, case_id: Option<CaseId>, branch: Option<&str>) -> Result<Vec<String>, TranscriptError> {
        let bucket = match case_id {
            Some(id) => id.as_hyphenated_string(),
            None => "scratch".to_string(),
        };
        let dir = self.data_dir.join("transcripts").join(bucket).join(branch_scope(branch));
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut sessions = Vec::new();
        for entry in fs::read_dir(&dir).map_err(|e| {
            TranscriptError::Io(format!("枚举会话目录 '{}' 失败: {e}", dir.display()))
        })? {
            let entry = entry.map_err(|e| TranscriptError::Io(e.to_string()))?;
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    sessions.push(stem.to_string());
                }
            }
        }
        sessions.sort();
        Ok(sessions)
    }

    /// Return the most recently modified session ID for `--continue`.
    pub fn latest_session_id(&self, case_id: Option<CaseId>, branch: Option<&str>) -> Result<Option<String>, TranscriptError> {
        let bucket = match case_id {
            Some(id) => id.as_hyphenated_string(),
            None => "scratch".to_string(),
        };
        let dir = self.data_dir.join("transcripts").join(bucket).join(branch_scope(branch));
        if !dir.is_dir() {
            return Ok(None);
        }
        let mut best: Option<(std::time::SystemTime, String)> = None;
        for entry in fs::read_dir(&dir).map_err(|e| {
            TranscriptError::Io(format!("枚举会话目录 '{}' 失败: {e}", dir.display()))
        })? {
            let entry = entry.map_err(|e| TranscriptError::Io(e.to_string()))?;
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    let mtime = entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    let take = match &best {
                        None => true,
                        Some((best_t, best_s)) => mtime > *best_t || (mtime == *best_t && stem > best_s.as_str()),
                    };
                    if take {
                        best = Some((mtime, stem.to_string()));
                    }
                }
            }
        }
        Ok(best.map(|(_, s)| s))
    }

}

fn validate_session_id(session_id: &str) -> Result<(), TranscriptError> {
    if session_id.is_empty()
        || session_id == "."
        || session_id == ".."
        || session_id.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        || session_id.chars().any(|c| c.is_control())
    {
        return Err(TranscriptError::InvalidSessionId(session_id.to_string()));
    }
    Ok(())
}

/// If an existing non-empty file does not end with `b'\n'`, append `b'\n'` and `flush()`
/// so subsequent `O_APPEND` writes never glue onto a crash-truncated half-line.
fn ensure_newline_terminated_if_nonempty(path: &Path) -> Result<(), TranscriptError> {
    let mut file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(TranscriptError::Io(format!(
                "检查会话日志末尾换行 '{}' 失败: {e}",
                path.display()
            )))
        }
    };

    let len = file
        .metadata()
        .map_err(|e| TranscriptError::Io(format!("读取会话日志元数据失败: {e}")))?
        .len();
    if len == 0 {
        return Ok(());
    }

    file.seek(SeekFrom::End(-1))
        .map_err(|e| TranscriptError::Io(format!("定位会话日志末字节失败: {e}")))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)
        .map_err(|e| TranscriptError::Io(format!("读取会话日志末字节失败: {e}")))?;
    if last[0] != b'\n' {
        file.seek(SeekFrom::End(0))
            .map_err(|e| TranscriptError::Io(format!("定位会话日志末尾失败: {e}")))?;
        file.write_all(b"\n")
            .map_err(|e| TranscriptError::Io(format!("补写会话日志末尾换行失败: {e}")))?;
        file.flush()
            .map_err(|e| TranscriptError::Io(format!("刷新补写换行失败: {e}")))?;
    }
    Ok(())
}

/// Read a JSONL file line-by-line with a strict `max_record_bytes` cap per line.
pub fn load_jsonl_file_bounded(
    path: &Path,
    max_record_bytes: usize,
) -> Result<LoadedTranscript, TranscriptError> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LoadedTranscript {
                records: Vec::new(),
                parse_errors: 0,
            });
        }
        Err(e) => {
            return Err(TranscriptError::Io(format!(
                "打开会话日志 '{}' 失败: {e}",
                path.display()
            )))
        }
    };

    let mut reader = BufReader::new(file);
    let mut records = Vec::new();
    let mut parse_errors = 0usize;
    let mut line_buf = Vec::new();

    loop {
        line_buf.clear();
        let mut oversized = false;

        loop {
            let available = reader
                .fill_buf()
                .map_err(|e| TranscriptError::Io(format!("读取会话日志失败: {e}")))?;
            if available.is_empty() {
                break;
            }
            if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
                let take = &available[..nl_pos];
                if !oversized && line_buf.len() + take.len() <= max_record_bytes {
                    line_buf.extend_from_slice(take);
                } else {
                    oversized = true;
                }
                reader.consume(nl_pos + 1);
                break;
            } else {
                let len = available.len();
                if !oversized && line_buf.len() + len <= max_record_bytes {
                    line_buf.extend_from_slice(available);
                } else {
                    oversized = true;
                }
                reader.consume(len);
            }
        }

        if line_buf.is_empty() && !oversized {
            // Check if EOF was reached cleanly.
            let available = reader
                .fill_buf()
                .map_err(|e| TranscriptError::Io(format!("读取会话日志失败: {e}")))?;
            if available.is_empty() {
                break;
            }
            continue;
        }

        if oversized {
            warn!(
                path = %path.display(),
                limit = max_record_bytes,
                "会话 JSONL 存在超长行（已跳过防 OOM）"
            );
            parse_errors += 1;
            continue;
        }

        let trimmed = trim_ascii_whitespace(&line_buf);
        if trimmed.is_empty() {
            continue;
        }

        match serde_json::from_slice::<TranscriptRecord>(trimmed) {
            Ok(rec) => records.push(rec),
            Err(err) => {
                warn!(
                    path = %path.display(),
                    error = %err,
                    "会话 JSONL 存在损坏行（已跳过并保留其余记录）"
                );
                parse_errors += 1;
            }
        }
    }

    Ok(LoadedTranscript {
        records,
        parse_errors,
    })
}

fn trim_ascii_whitespace(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map(|idx| idx + 1)
        .unwrap_or(start);
    &bytes[start..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_meta(session_id: &str) -> TranscriptRecord {
        TranscriptRecord::SessionMeta {
            session_id: session_id.to_string(),
            case_id: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            model: None,
        }
    }

    fn temp_data_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "clinical_os_transcript_{tag}_{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn delete_session_removes_existing_and_returns_false_when_missing() {
        let dir = temp_data_dir("delete_basic");
        let store = TranscriptStore::new(&dir);

        assert!(!store.delete_session(None, None, "missing-sess").unwrap());

        store
            .append(None, None, "sess-1", &sample_meta("sess-1"))
            .unwrap();
        let path = store.session_path(None, None, "sess-1").unwrap();
        assert!(path.is_file());

        assert!(store.delete_session(None, None, "sess-1").unwrap());
        assert!(!path.exists());
        assert!(!store.delete_session(None, None, "sess-1").unwrap());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_session_is_scoped_by_case_and_branch() {
        let dir = temp_data_dir("delete_scope");
        let store = TranscriptStore::new(&dir);
        let case_id = CaseId::new_v4();

        store
            .append(Some(case_id), Some("visit-a"), "shared-sid", &sample_meta("shared-sid"))
            .unwrap();
        store
            .append(Some(case_id), Some("visit-b"), "shared-sid", &sample_meta("shared-sid"))
            .unwrap();

        assert!(store
            .delete_session(Some(case_id), Some("visit-a"), "shared-sid")
            .unwrap());
        assert!(!store
            .session_path(Some(case_id), Some("visit-a"), "shared-sid")
            .unwrap()
            .exists());
        assert!(store
            .session_path(Some(case_id), Some("visit-b"), "shared-sid")
            .unwrap()
            .exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_session_rejects_invalid_session_id() {
        let dir = temp_data_dir("delete_invalid");
        let store = TranscriptStore::new(&dir);

        for bad in ["", ".", "..", "a/b", "a\\b", "bad:id", "bad*id"] {
            let err = store.delete_session(None, None, bad).unwrap_err();
            assert!(matches!(err, TranscriptError::InvalidSessionId(_)), "expected InvalidSessionId for {bad:?}, got {err:?}");
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
