use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Deterministic verification status under invariant 2 (no fail-open).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum CheckStatus {
    Pass,
    Unverified,
    Fail,
}

impl CheckStatus {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Unverified => "UNVERIFIED",
            Self::Fail => "FAIL",
        }
    }
}

impl fmt::Display for CheckStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Category of a deterministic check specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckKind {
    VerifyQuote,
    Calc,
    DateDiff,
    Custom,
}

/// Deterministic check specification recorded for a branch HEAD commit.
///
/// Decoupled from `src/transcript/` and `src/source/` so Phase 1 tests and
/// Phase 2/4 tools can both drive verification cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CheckSpec {
    VerifyQuote {
        id: String,
        rel_path: String,
        quote: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_sha256: Option<String>,
    },
    Calc {
        id: String,
        expression: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_result: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        precision: Option<usize>,
    },
    DateDiff {
        id: String,
        occurred_at: String,
        reference_date: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_days: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_range: Option<(i64, i64)>,
    },
    Custom {
        id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_rel_path: Option<String>,
        #[serde(default)]
        payload: serde_json::Value,
    },
}

impl CheckSpec {
    pub fn id(&self) -> &str {
        match self {
            Self::VerifyQuote { id, .. }
            | Self::Calc { id, .. }
            | Self::DateDiff { id, .. }
            | Self::Custom { id, .. } => id,
        }
    }

    pub fn kind(&self) -> CheckKind {
        match self {
            Self::VerifyQuote { .. } => CheckKind::VerifyQuote,
            Self::Calc { .. } => CheckKind::Calc,
            Self::DateDiff { .. } => CheckKind::DateDiff,
            Self::Custom { .. } => CheckKind::Custom,
        }
    }

    pub fn source_rel_path(&self) -> Option<&str> {
        match self {
            Self::VerifyQuote { rel_path, .. } => Some(rel_path.as_str()),
            Self::Custom {
                source_rel_path, ..
            } => source_rel_path.as_deref(),
            Self::Calc { .. } | Self::DateDiff { .. } => None,
        }
    }
}

/// Evaluation outcome of a single `CheckSpec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub spec_id: String,
    pub kind: CheckKind,
    pub status: CheckStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_rel_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_excerpt: Option<String>,
}

/// Authoritative verification report bound to a branch HEAD commit SHA and stored in git notes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyReport {
    pub branch_head: String,
    pub generated_at: String,
    pub check_specs: Vec<CheckSpec>,
    pub results: Vec<CheckResult>,
    pub pass_count: usize,
    pub unverified_count: usize,
    pub fail_count: usize,
    pub overall_status: CheckStatus,
    /// True when the evaluated `proposal.claims` snapshot was declared at an older branch HEAD.
    #[serde(default)]
    pub claims_stale: bool,
    pub report_sha256: String,
}

#[derive(Serialize)]
struct ReportDigestPayload<'a> {
    branch_head: &'a str,
    generated_at: &'a str,
    check_specs: &'a [CheckSpec],
    results: &'a [CheckResult],
    pass_count: usize,
    unverified_count: usize,
    fail_count: usize,
    overall_status: CheckStatus,
    claims_stale: bool,
}

impl VerifyReport {
    /// Construct a `VerifyReport` from evaluated `results`, enforcing the three-light rules:
    /// - Any `Fail` -> overall `Fail`
    /// - Zero `Fail` and (`Unverified > 0` or `results.is_empty()`) -> overall `Unverified` (never fail-open)
    /// - All `Pass` with `results.len() >= 1` -> overall `Pass`
    pub fn from_results(
        branch_head: impl Into<String>,
        check_specs: Vec<CheckSpec>,
        results: Vec<CheckResult>,
    ) -> Self {
        let generated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        Self::from_results_at(branch_head, generated_at, check_specs, results)
    }

    pub fn from_results_at(
        branch_head: impl Into<String>,
        generated_at: impl Into<String>,
        check_specs: Vec<CheckSpec>,
        results: Vec<CheckResult>,
    ) -> Self {
        let branch_head = branch_head.into();
        let generated_at = generated_at.into();
        let (pass_count, unverified_count, fail_count, overall_status) =
            summarize_results(&results);

        let mut report = Self {
            branch_head,
            generated_at,
            check_specs,
            results,
            pass_count,
            unverified_count,
            fail_count,
            overall_status,
            claims_stale: false,
            report_sha256: String::new(),
        };
        report.report_sha256 = report.compute_sha256();
        report
    }

    /// Mark a report whose non-empty `claims` snapshot was declared at an older HEAD as stale.
    /// A real FAIL remains FAIL (still hard-blocks); otherwise the report is honestly UNVERIFIED.
    pub fn mark_claims_stale(mut self) -> Self {
        self.claims_stale = true;
        if self.overall_status != CheckStatus::Fail {
            self.overall_status = CheckStatus::Unverified;
        }
        self.report_sha256 = self.compute_sha256();
        self
    }

    /// Returns `true` when zero deterministic checks were executed (`0/0/0`), i.e. a pure
    /// clinical note with no machine-checked assertions (still recorded as `UNVERIFIED`,
    /// never fail-open as `PASS`, but distinct from an actual source-missing / hash-drift alert).
    pub fn is_no_checks(&self) -> bool {
        self.results.is_empty()
    }

    /// Format the `Verified-Summary` commit trailer value.
    pub fn summary_trailer(&self) -> String {
        let stale = if self.claims_stale {
            ", stale=true"
        } else {
            ""
        };
        format!(
            "{} (pass={}, unverified={}, fail={}{})",
            self.overall_status.as_str(),
            self.pass_count,
            self.unverified_count,
            self.fail_count,
            stale
        )
    }

    /// Re-check every source-backed entry against the live disk file SHA-256 (TOCTOU guard).
    ///
    /// If a source file is missing, unreadable, or its live SHA-256 differs from the recorded
    /// `source_sha256`, ONLY that affected item is marked `Unverified` (never silently re-judged
    /// back to `Pass`). Unaffected checks keep their original status. If any item becomes
    /// `Unverified` (and no `Fail` remains), the overall report status downgrades to `Unverified`.
    pub fn apply_live_source_toctou_check(
        &self,
        live_source: Option<&dyn LiveSourceSha256>,
    ) -> Self {
        let mut updated_results = self.results.clone();
        let mut changed = false;

        for item in &mut updated_results {
            let Some(rel_path) = item.source_rel_path.as_deref() else {
                continue;
            };
            let Some(recorded_sha) = item.source_sha256.as_deref() else {
                if item.status == CheckStatus::Pass {
                    item.status = CheckStatus::Unverified;
                    item.detail = format!(
                        "{} [复核降级：源校验项缺少 source_sha256 记录]",
                        item.detail
                    );
                    changed = true;
                }
                continue;
            };

            let live_check = match live_source {
                None => Err("未配置只读源目录（--source-dir 或插件 sources/），无法复核源文件实时 sha256".to_string()),
                Some(resolver) => resolver.live_sha256(rel_path),
            };

            match live_check {
                Ok(live_sha) if live_sha == recorded_sha => {}
                Ok(live_sha) => {
                    item.status = CheckStatus::Unverified;
                    item.detail = format!(
                        "{} [源文件 '{rel_path}' 实时 sha256 已变更: 记录={recorded_sha}, 当前={live_sha}，原校验失效]",
                        item.detail
                    );
                    changed = true;
                }
                Err(reason) => {
                    item.status = CheckStatus::Unverified;
                    item.detail = format!("{} [源文件复核失效: {reason}]", item.detail);
                    changed = true;
                }
            }
        }

        if !changed {
            return self.clone();
        }

        let (pass_count, unverified_count, fail_count, overall_status) =
            summarize_results(&updated_results);
        let mut downgraded = Self {
            branch_head: self.branch_head.clone(),
            generated_at: self.generated_at.clone(),
            check_specs: self.check_specs.clone(),
            results: updated_results,
            pass_count,
            unverified_count,
            fail_count,
            overall_status: if self.claims_stale && overall_status != CheckStatus::Fail {
                CheckStatus::Unverified
            } else {
                overall_status
            },
            claims_stale: self.claims_stale,
            report_sha256: String::new(),
        };
        downgraded.report_sha256 = downgraded.compute_sha256();
        downgraded
    }

    fn compute_sha256(&self) -> String {
        let payload = ReportDigestPayload {
            branch_head: &self.branch_head,
            generated_at: &self.generated_at,
            check_specs: &self.check_specs,
            results: &self.results,
            pass_count: self.pass_count,
            unverified_count: self.unverified_count,
            fail_count: self.fail_count,
            overall_status: self.overall_status,
            claims_stale: self.claims_stale,
        };
        let bytes = serde_json::to_vec(&payload).unwrap_or_default();
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        format!("{:x}", hasher.finalize())
    }
}

fn summarize_results(results: &[CheckResult]) -> (usize, usize, usize, CheckStatus) {
    let mut pass_count = 0usize;
    let mut unverified_count = 0usize;
    let mut fail_count = 0usize;

    for r in results {
        match r.status {
            CheckStatus::Pass => pass_count += 1,
            CheckStatus::Unverified => unverified_count += 1,
            CheckStatus::Fail => fail_count += 1,
        }
    }

    let overall = if fail_count > 0 {
        CheckStatus::Fail
    } else if unverified_count > 0 || results.is_empty() {
        CheckStatus::Unverified
    } else {
        CheckStatus::Pass
    };

    (pass_count, unverified_count, fail_count, overall)
}

/// Thin live-disk source SHA-256 lookup abstraction used during TOCTOU re-checks.
pub trait LiveSourceSha256: Send + Sync {
    fn live_sha256(&self, rel_path: &str) -> Result<String, String>;
}

impl LiveSourceSha256 for Path {
    fn live_sha256(&self, rel_path: &str) -> Result<String, String> {
        resolve_safe_source_path(self, rel_path).and_then(|full_path| {
            compute_file_sha256(&full_path)
                .map_err(|e| format!("读取源文件 '{rel_path}' 失败: {e}"))
        })
    }
}

impl LiveSourceSha256 for PathBuf {
    fn live_sha256(&self, rel_path: &str) -> Result<String, String> {
        self.as_path().live_sha256(rel_path)
    }
}

/// Deterministic evaluator interface decoupled from concrete source directory layout.
pub trait CheckEvaluator: Send + Sync {
    fn evaluate(&self, spec: &CheckSpec) -> CheckResult;
}

impl<F> CheckEvaluator for F
where
    F: Fn(&CheckSpec) -> CheckResult + Send + Sync,
{
    fn evaluate(&self, spec: &CheckSpec) -> CheckResult {
        (self)(spec)
    }
}

/// Conservative fallback evaluator that marks every check `Unverified` (never fail-open).
///
/// Useful when no Phase 2 source/math evaluator is attached yet.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnverifiedFallbackEvaluator;

impl CheckEvaluator for UnverifiedFallbackEvaluator {
    fn evaluate(&self, spec: &CheckSpec) -> CheckResult {
        CheckResult {
            spec_id: spec.id().to_string(),
            kind: spec.kind(),
            status: CheckStatus::Unverified,
            source_rel_path: spec.source_rel_path().map(ToOwned::to_owned),
            source_sha256: None,
            detail: "尚未接入确定性校验器，诚实标为 UNVERIFIED".to_string(),
            context_excerpt: None,
        }
    }
}

/// Safely resolve `rel_path` under `source_root` without directory traversal.
pub fn resolve_safe_source_path(source_root: &Path, rel_path: &str) -> Result<PathBuf, String> {
    if rel_path.trim().is_empty() {
        return Err("源相对路径不能为空".to_string());
    }
    let rel = Path::new(rel_path);
    if rel.is_absolute() {
        return Err(format!("源路径 '{rel_path}' 必须为相对路径"));
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(_) => {}
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("源路径 '{rel_path}' 存在越界路径段"));
            }
        }
    }

    let canon_root = dunce::canonicalize(source_root)
        .map_err(|e| format!("无法解析源目录 '{}': {e}", source_root.display()))?;
    let candidate = canon_root.join(rel);
    let canon_target = dunce::canonicalize(&candidate)
        .map_err(|e| format!("无法访问源文件 '{rel_path}': {e}"))?;
    if !canon_target.starts_with(&canon_root) {
        return Err(format!("源路径 '{rel_path}' 逃逸出只读源目录"));
    }
    Ok(canon_target)
}

/// Compute lowercase hex SHA-256 of raw disk file bytes.
pub fn compute_file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_specs_is_never_pass_and_fail_dominates() {
        let empty = VerifyReport::from_results("abc", vec![], vec![]);
        assert_eq!(empty.overall_status, CheckStatus::Unverified);

        let mixed = VerifyReport::from_results(
            "abc",
            vec![],
            vec![
                CheckResult {
                    spec_id: "1".into(),
                    kind: CheckKind::Calc,
                    status: CheckStatus::Pass,
                    source_rel_path: None,
                    source_sha256: None,
                    detail: "ok".into(),
                    context_excerpt: None,
                },
                CheckResult {
                    spec_id: "2".into(),
                    kind: CheckKind::VerifyQuote,
                    status: CheckStatus::Fail,
                    source_rel_path: Some("a.md".into()),
                    source_sha256: Some("deadbeef".into()),
                    detail: "mismatch".into(),
                    context_excerpt: None,
                },
            ],
        );
        assert_eq!(mixed.overall_status, CheckStatus::Fail);

        let passing = VerifyReport::from_results(
            "abc",
            vec![],
            vec![CheckResult {
                spec_id: "1".into(),
                kind: CheckKind::Calc,
                status: CheckStatus::Pass,
                source_rel_path: None,
                source_sha256: None,
                detail: "ok".into(),
                context_excerpt: None,
            }],
        );
        assert_eq!(
            (
                passing.summary_trailer().as_str(),
                passing.mark_claims_stale().summary_trailer().as_str()
            ),
            (
                "PASS (pass=1, unverified=0, fail=0)",
                "UNVERIFIED (pass=1, unverified=0, fail=0, stale=true)"
            )
        );
    }

    #[test]
    fn resolve_safe_source_path_rejects_traversal() {
        let dir = std::env::temp_dir().join(format!("clinical-os-vm-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(resolve_safe_source_path(&dir, "../outside.txt").is_err());
        assert!(resolve_safe_source_path(&dir, "/abs/path.txt").is_err());
        assert!(resolve_safe_source_path(&dir, "").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
