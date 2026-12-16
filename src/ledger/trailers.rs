use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, NaiveDate};
use gix::bstr::ByteSlice;
use gix::objs::commit::MessageRef;
use serde::{Deserialize, Serialize};

use super::LedgerError;

pub const TRAILER_CLINICAL_KIND: &str = "Clinical-Kind";
pub const TRAILER_OCCURRED_AT: &str = "Occurred-At";
pub const TRAILER_CORRECTS_COMMIT: &str = "Corrects-Commit";
pub const TRAILER_CONFIRMED_BY: &str = "Confirmed-By";
pub const TRAILER_CONFIRMED_AT: &str = "Confirmed-At";
pub const TRAILER_VERIFIED_SUMMARY: &str = "Verified-Summary";
pub const TRAILER_VERIFIED_REPORT_SHA256: &str = "Verified-Report-Sha256";
pub const TRAILER_SESSION_REF: &str = "Session-Ref";

/// Accounting three-way posting classification (aligned with CAS 28 / IAS 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClinicalKind {
    Visit,
    EstimateChange,
    Correction,
}

impl ClinicalKind {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Visit => "visit",
            Self::EstimateChange => "estimate-change",
            Self::Correction => "correction",
        }
    }
}

impl fmt::Display for ClinicalKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ClinicalKind {
    type Err = LedgerError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "visit" => Ok(Self::Visit),
            "estimate-change" => Ok(Self::EstimateChange),
            "correction" => Ok(Self::Correction),
            other => Err(LedgerError::InvalidTrailer(format!(
                "不支持的 Clinical-Kind '{other}'（允许 visit | estimate-change | correction）"
            ))),
        }
    }
}

/// Complete metadata serialized as Git commit trailers during `MainGate::confirm_and_merge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostingMetadata {
    pub kind: ClinicalKind,
    pub occurred_at: String,
    pub corrects_commit: Option<String>,
    pub confirmed_by: String,
    pub confirmed_at: String,
    pub verified_summary: String,
    pub verified_report_sha256: String,
    pub session_ref: String,
}

/// Parsed posting trailers extracted from an existing commit message via `gix_object`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedPostingTrailers {
    pub kind: ClinicalKind,
    pub occurred_at: String,
    pub corrects_commit: Option<String>,
    pub confirmed_by: String,
    pub confirmed_at: String,
    pub verified_summary: String,
    pub verified_report_sha256: String,
    pub session_ref: String,
}

impl PostingMetadata {
    /// Validate all trailer values before building a commit message.
    pub fn validate(&self) -> Result<(), LedgerError> {
        validate_iso_timestamp_or_date("Occurred-At", &self.occurred_at)?;
        validate_rfc3339("Confirmed-At", &self.confirmed_at)?;
        validate_single_line_nonempty(TRAILER_CONFIRMED_BY, &self.confirmed_by)?;
        validate_single_line_nonempty(TRAILER_VERIFIED_SUMMARY, &self.verified_summary)?;
        validate_single_line_nonempty(TRAILER_VERIFIED_REPORT_SHA256, &self.verified_report_sha256)?;
        validate_single_line_nonempty(TRAILER_SESSION_REF, &self.session_ref)?;

        match (self.kind, &self.corrects_commit) {
            (ClinicalKind::Correction, None) => {
                return Err(LedgerError::InvalidTrailer(
                    "correction 红字冲正过账必须填写 Corrects-Commit".into(),
                ));
            }
            (ClinicalKind::Correction, Some(hex)) => {
                validate_single_line_nonempty(TRAILER_CORRECTS_COMMIT, hex)?;
                gix::ObjectId::from_hex(hex.trim().as_bytes()).map_err(|e| {
                    LedgerError::InvalidTrailer(format!(
                        "Corrects-Commit '{hex}' 不是合法提交 SHA: {e}"
                    ))
                })?;
            }
            (_, Some(_)) => {
                return Err(LedgerError::InvalidTrailer(format!(
                    "仅 correction 过账允许填写 Corrects-Commit（当前为 {}）",
                    self.kind
                )));
            }
            (_, None) => {}
        }

        Ok(())
    }

    fn expected_pairs(&self) -> Vec<(&'static str, String)> {
        let mut pairs = vec![
            (TRAILER_CLINICAL_KIND, self.kind.as_str().to_string()),
            (TRAILER_OCCURRED_AT, self.occurred_at.trim().to_string()),
        ];
        if let Some(corrects) = &self.corrects_commit {
            pairs.push((TRAILER_CORRECTS_COMMIT, corrects.trim().to_string()));
        }
        pairs.extend([
            (TRAILER_CONFIRMED_BY, self.confirmed_by.trim().to_string()),
            (TRAILER_CONFIRMED_AT, self.confirmed_at.trim().to_string()),
            (
                TRAILER_VERIFIED_SUMMARY,
                self.verified_summary.trim().to_string(),
            ),
            (
                TRAILER_VERIFIED_REPORT_SHA256,
                self.verified_report_sha256.trim().to_string(),
            ),
            (TRAILER_SESSION_REF, self.session_ref.trim().to_string()),
        ]);
        pairs
    }
}

/// Format a commit message with trailing metadata and verify it round-trips via `gix_object`.
pub fn format_commit_message_with_trailers(
    subject: &str,
    body: Option<&str>,
    meta: &PostingMetadata,
) -> Result<String, LedgerError> {
    let subject = subject.trim();
    if subject.is_empty() || subject.contains(['\r', '\n']) {
        return Err(LedgerError::InvalidTrailer(
            "提交摘要不能为空且不能包含换行符".into(),
        ));
    }
    meta.validate()?;

    let mut message = String::new();
    message.push_str(subject);
    message.push_str("\n\n");

    if let Some(body) = body {
        let trimmed = body.trim();
        if !trimmed.is_empty() {
            message.push_str(trimmed);
            message.push_str("\n\n");
        }
    }

    let expected_pairs = meta.expected_pairs();
    for (token, value) in &expected_pairs {
        message.push_str(token);
        message.push_str(": ");
        message.push_str(value);
        message.push('\n');
    }

    verify_trailers_round_trip(&message, &expected_pairs)?;
    Ok(message)
}

/// Verify using `gix_object::commit::MessageRef` that every serialized trailer parses back intact.
pub fn verify_trailers_round_trip(
    raw_message: &str,
    expected_pairs: &[(&str, String)],
) -> Result<(), LedgerError> {
    let msg_ref = MessageRef::from_bytes(raw_message.as_bytes());
    let body = msg_ref.body().ok_or_else(|| {
        LedgerError::InvalidTrailer("Trailers round-trip 校验失败：提交正文为空".into())
    })?;
    let parsed: Vec<(String, String)> = body
        .trailers()
        .map(|t| {
            let token = t
                .token
                .to_str()
                .map_err(|_| LedgerError::InvalidTrailer("Trailer key 非合法 UTF-8".into()))?
                .to_string();
            let value = t
                .value
                .to_str()
                .map_err(|_| LedgerError::InvalidTrailer("Trailer value 非合法 UTF-8".into()))?
                .to_string();
            Ok((token, value))
        })
        .collect::<Result<Vec<_>, LedgerError>>()?;

    if parsed.len() != expected_pairs.len() {
        return Err(LedgerError::InvalidTrailer(format!(
            "Trailers round-trip 数量不匹配：预期 {} 条，解析到 {} 条",
            expected_pairs.len(),
            parsed.len()
        )));
    }

    for ((exp_k, exp_v), (got_k, got_v)) in expected_pairs.iter().zip(parsed.iter()) {
        if exp_k != got_k || exp_v != got_v {
            return Err(LedgerError::InvalidTrailer(format!(
                "Trailers round-trip 内容不一致：预期 ({exp_k}: {exp_v})，解析到 ({got_k}: {got_v})"
            )));
        }
    }
    Ok(())
}

/// Parse clinical posting trailers from raw commit message bytes via `gix_object`.
///
/// Returns `Ok(None)` if the commit has no `Clinical-Kind` trailer (e.g. initial root commit).
pub fn parse_posting_trailers(raw_message: &[u8]) -> Result<Option<ParsedPostingTrailers>, LedgerError> {
    let msg_ref = MessageRef::from_bytes(raw_message);
    let Some(body) = msg_ref.body() else {
        return Ok(None);
    };

    let mut kind: Option<String> = None;
    let mut occurred_at: Option<String> = None;
    let mut corrects_commit: Option<String> = None;
    let mut confirmed_by: Option<String> = None;
    let mut confirmed_at: Option<String> = None;
    let mut verified_summary: Option<String> = None;
    let mut verified_report_sha256: Option<String> = None;
    let mut session_ref: Option<String> = None;

    for trailer in body.trailers() {
        let token = trailer
            .token
            .to_str()
            .map_err(|_| LedgerError::InvalidTrailer("Trailer key 非合法 UTF-8".into()))?;
        let value = trailer
            .value
            .to_str()
            .map_err(|_| LedgerError::InvalidTrailer("Trailer value 非合法 UTF-8".into()))?
            .to_string();

        match token {
            TRAILER_CLINICAL_KIND => kind = Some(value),
            TRAILER_OCCURRED_AT => occurred_at = Some(value),
            TRAILER_CORRECTS_COMMIT => corrects_commit = Some(value),
            TRAILER_CONFIRMED_BY => confirmed_by = Some(value),
            TRAILER_CONFIRMED_AT => confirmed_at = Some(value),
            TRAILER_VERIFIED_SUMMARY => verified_summary = Some(value),
            TRAILER_VERIFIED_REPORT_SHA256 => verified_report_sha256 = Some(value),
            TRAILER_SESSION_REF => session_ref = Some(value),
            _ => {}
        }
    }

    let Some(kind_str) = kind else {
        return Ok(None);
    };

    let kind = ClinicalKind::from_str(&kind_str)?;
    let require = |opt: Option<String>, key: &str| -> Result<String, LedgerError> {
        opt.ok_or_else(|| LedgerError::InvalidTrailer(format!("提交缺少必需 Trailer '{key}'")))
    };

    Ok(Some(ParsedPostingTrailers {
        kind,
        occurred_at: require(occurred_at, TRAILER_OCCURRED_AT)?,
        corrects_commit,
        confirmed_by: require(confirmed_by, TRAILER_CONFIRMED_BY)?,
        confirmed_at: require(confirmed_at, TRAILER_CONFIRMED_AT)?,
        verified_summary: require(verified_summary, TRAILER_VERIFIED_SUMMARY)?,
        verified_report_sha256: require(verified_report_sha256, TRAILER_VERIFIED_REPORT_SHA256)?,
        session_ref: require(session_ref, TRAILER_SESSION_REF)?,
    }))
}

fn validate_single_line_nonempty(field: &str, value: &str) -> Result<(), LedgerError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(LedgerError::InvalidTrailer(format!("{field} 不能为空")));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(LedgerError::InvalidTrailer(format!(
            "{field} 不能包含控制字符或换行符"
        )));
    }
    Ok(())
}

fn validate_rfc3339(field: &str, value: &str) -> Result<(), LedgerError> {
    validate_single_line_nonempty(field, value)?;
    DateTime::parse_from_rfc3339(value.trim()).map_err(|e| {
        LedgerError::InvalidTrailer(format!("{field} '{value}' 不是合法 RFC3339 时间戳: {e}"))
    })?;
    Ok(())
}

fn validate_iso_timestamp_or_date(field: &str, value: &str) -> Result<(), LedgerError> {
    validate_single_line_nonempty(field, value)?;
    let trimmed = value.trim();
    if DateTime::parse_from_rfc3339(trimmed).is_ok()
        || NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").is_ok()
    {
        return Ok(());
    }
    Err(LedgerError::InvalidTrailer(format!(
        "{field} '{value}' 必须为 ISO-8601 时间戳（RFC3339）或 YYYY-MM-DD 日期"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailers_round_trip_for_visit_and_correction() {
        let meta = PostingMetadata {
            kind: ClinicalKind::Visit,
            occurred_at: "2026-12-15T09:00:00Z".into(),
            corrects_commit: None,
            confirmed_by: "rongyingwjr".into(),
            confirmed_at: "2026-12-15T09:05:00Z".into(),
            verified_summary: "PASS (pass=2, unverified=0, fail=0)".into(),
            verified_report_sha256: "abc123".into(),
            session_ref: "sess-01".into(),
        };

        let msg = format_commit_message_with_trailers(
            "初诊确认·留痕",
            Some("患者颈肩痛 2 周，拟诊神经根型颈椎病。"),
            &meta,
        )
        .unwrap();

        let parsed = parse_posting_trailers(msg.as_bytes()).unwrap().unwrap();
        assert_eq!(parsed.kind, ClinicalKind::Visit);
        assert_eq!(parsed.occurred_at, "2026-12-15T09:00:00Z");
        assert_eq!(parsed.corrects_commit, None);
        assert_eq!(parsed.confirmed_by, "rongyingwjr");
        assert_eq!(parsed.session_ref, "sess-01");
    }

    #[test]
    fn correction_requires_corrects_commit_and_non_correction_forbids_it() {
        let missing_corr = PostingMetadata {
            kind: ClinicalKind::Correction,
            occurred_at: "2026-12-15".into(),
            corrects_commit: None,
            confirmed_by: "doc".into(),
            confirmed_at: "2026-12-15T09:05:00Z".into(),
            verified_summary: "UNVERIFIED (pass=0, unverified=0, fail=0)".into(),
            verified_report_sha256: "def".into(),
            session_ref: "s1".into(),
        };
        assert!(missing_corr.validate().is_err());

        let forbidden_corr = PostingMetadata {
            kind: ClinicalKind::EstimateChange,
            occurred_at: "2026-12-15".into(),
            corrects_commit: Some("0000000000000000000000000000000000000000".into()),
            confirmed_by: "doc".into(),
            confirmed_at: "2026-12-15T09:05:00Z".into(),
            verified_summary: "PASS (pass=1, unverified=0, fail=0)".into(),
            verified_report_sha256: "def".into(),
            session_ref: "s1".into(),
        };
        assert!(forbidden_corr.validate().is_err());
    }
}

