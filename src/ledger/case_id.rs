use std::fmt;
use std::str::FromStr;

use gix::bstr::ByteSlice;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

use super::LedgerError;

const CLINICAL_SECTION: &str = "clinical";
const CASE_ID_KEY: &str = "caseId";
const LAST_KNOWN_MAIN_KEY: &str = "lastKnownMain";

/// Stable identifier for a clinical case repository, stored in repo-local `.git/config`.
///
/// Kept outside the business file tree so the working tree remains 100% pure while
/// travelling automatically when the repository directory is moved or renamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CaseId(Uuid);

impl Serialize for CaseId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.as_hyphenated_string())
    }
}

impl<'de> Deserialize<'de> for CaseId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        CaseId::from_str(&s).map_err(serde::de::Error::custom)
    }
}

impl CaseId {
    /// Generate a new random v4 case identifier.
    pub fn new_v4() -> Self {
        Self(Uuid::new_v4())
    }

    /// Return the underlying UUID.
    pub fn as_uuid(&self) -> Uuid {
        self.0
    }

    /// Return the canonical hyphenated lowercase UUID string.
    pub fn as_hyphenated_string(&self) -> String {
        self.0.hyphenated().to_string()
    }
}

impl fmt::Display for CaseId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.hyphenated())
    }
}

impl FromStr for CaseId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(s.trim()).map(Self)
    }
}

/// Read `clinical.caseId` from `.git/config` if present, or initialize and persist a new UUIDv4.
pub fn read_or_init_case_id(repo: &mut gix::Repository) -> Result<CaseId, LedgerError> {
    if let Some(existing) = read_case_id(repo)? {
        return Ok(existing);
    }

    let case_id = CaseId::new_v4();
    write_case_id(repo, case_id)?;
    repo.reload()
        .map_err(|err| LedgerError::git("重新加载病例仓配置以确认 caseId 失败", err))?;
    Ok(case_id)
}

/// Read `clinical.caseId` from the repository's local configuration.
pub fn read_case_id(repo: &gix::Repository) -> Result<Option<CaseId>, LedgerError> {
    let snapshot = repo.config_snapshot();
    let Some(raw) = snapshot.string(format!("{CLINICAL_SECTION}.{CASE_ID_KEY}").as_str()) else {
        return Ok(None);
    };
    let s = raw
        .to_str()
        .map_err(|_| LedgerError::InvalidConfig("clinical.caseId 不是合法 UTF-8".into()))?;
    let parsed = CaseId::from_str(s)
        .map_err(|e| LedgerError::InvalidConfig(format!("clinical.caseId 格式非法 ({s}): {e}")))?;
    Ok(Some(parsed))
}

/// Persist `clinical.caseId` atomically into repo-local `.git/config`.
pub fn write_case_id(repo: &gix::Repository, case_id: CaseId) -> Result<(), LedgerError> {
    let config_path = repo
        .config_path(gix::config::Source::Local)
        .map_err(|err| LedgerError::git("定位病例仓本地 .git/config 失败", err))?;
    let mut tx = repo
        .config_file_mut(&config_path)
        .map_err(|err| super::map_gix_lock_error("锁定本地 .git/config 写入 clinical.caseId", &config_path, err))?;
    let value = case_id.as_hyphenated_string();
    tx.set_raw_value_by(CLINICAL_SECTION, None, CASE_ID_KEY, value.as_bytes())
        .map_err(|err| LedgerError::InvalidConfig(format!("写入 clinical.caseId 失败: {err}")))?;
    tx.commit()
        .map_err(|err| super::map_gix_lock_error("提交本地 .git/config clinical.caseId", &config_path, err))?;
    Ok(())
}

/// Read the optional `clinical.lastKnownMain` OID recorded in repo-local `.git/config`.
pub fn read_last_known_main(repo: &gix::Repository) -> Result<Option<gix::ObjectId>, LedgerError> {
    let snapshot = repo.config_snapshot();
    let Some(raw) = snapshot.string(format!("{CLINICAL_SECTION}.{LAST_KNOWN_MAIN_KEY}").as_str()) else {
        return Ok(None);
    };
    let s = raw
        .to_str()
        .map_err(|_| LedgerError::InvalidConfig("clinical.lastKnownMain 不是合法 UTF-8".into()))?;
    let oid = gix::ObjectId::from_hex(s.trim().as_bytes())
        .map_err(|e| LedgerError::InvalidConfig(format!("clinical.lastKnownMain 不是合法 SHA ({s}): {e}")))?;
    Ok(Some(oid))
}

/// Persist `clinical.lastKnownMain` into repo-local `.git/config`.
pub fn write_last_known_main(repo: &mut gix::Repository, main_oid: gix::ObjectId) -> Result<(), LedgerError> {
    let config_path = repo
        .config_path(gix::config::Source::Local)
        .map_err(|err| LedgerError::git("定位病例仓本地 .git/config 失败", err))?;
    let mut tx = repo
        .config_file_mut(&config_path)
        .map_err(|err| super::map_gix_lock_error("锁定本地 .git/config 写入 lastKnownMain", &config_path, err))?;
    let hex = main_oid.to_string();
    tx.set_raw_value_by(CLINICAL_SECTION, None, LAST_KNOWN_MAIN_KEY, hex.as_bytes())
        .map_err(|err| LedgerError::InvalidConfig(format!("写入 clinical.lastKnownMain 失败: {err}")))?;
    tx.commit()
        .map_err(|err| super::map_gix_lock_error("提交本地 .git/config lastKnownMain", &config_path, err))?;
    repo.reload()
        .map_err(|err| LedgerError::git("重新加载病例仓配置失败", err))?;
    Ok(())
}
