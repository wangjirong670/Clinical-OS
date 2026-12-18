use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use serde::{Deserialize, Serialize};

use super::{ClinicalKind, LedgerError, MainCommitSummary};

/// One posting commit projected onto the read-only clinical timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineEntry {
    pub commit_oid: String,
    pub subject: String,
    pub kind: ClinicalKind,
    pub occurred_at: String,
    pub effective: bool,
    pub corrected_by: Vec<String>,
    pub corrects_commit: Option<String>,
}

struct ProjectedEntry {
    sort_key: DateTime<Utc>,
    chain_index: usize,
    entry: TimelineEntry,
}

/// Project `main`'s first-parent posting history (newest-first, as returned by
/// `CaseRepo::main_first_parent_history`) in ascending business-time order.
///
/// `Occurred-At` RFC3339 values are compared as absolute instants; date-only values use
/// 00:00 UTC on that date. Equal instants retain old-to-new main first-parent chain order.
/// Corrections only mark their direct target; no transitive restoration is invented.
#[allow(clippy::result_large_err)]
pub fn project_timeline(
    history_newest_first: &[MainCommitSummary],
) -> Result<Vec<TimelineEntry>, LedgerError> {
    let mut corrected_by: HashMap<String, Vec<String>> = HashMap::new();
    for item in history_newest_first.iter().rev() {
        let Some(trailers) = item.trailers.as_ref() else {
            continue;
        };
        if let Some(target) = trailers.corrects_commit.as_deref() {
            corrected_by
                .entry(oid_key(target))
                .or_default()
                .push(item.commit_oid.clone());
        }
    }

    let mut projected = Vec::new();
    let mut chain_index = 0usize;
    for item in history_newest_first.iter().rev() {
        let Some(trailers) = item.trailers.as_ref() else {
            continue;
        };
        let sort_key = occurred_at_sort_key(&trailers.occurred_at).ok_or_else(|| {
            LedgerError::InvalidTrailer(format!(
                "时间线投影无法解析提交 {} 的 Occurred-At '{}'（需 RFC3339 或 YYYY-MM-DD）",
                item.commit_oid, trailers.occurred_at
            ))
        })?;
        let direct_corrections = corrected_by
            .get(&oid_key(&item.commit_oid))
            .cloned()
            .unwrap_or_default();
        projected.push(ProjectedEntry {
            sort_key,
            chain_index,
            entry: TimelineEntry {
                commit_oid: item.commit_oid.clone(),
                subject: item.subject.clone(),
                kind: trailers.kind,
                occurred_at: trailers.occurred_at.clone(),
                effective: direct_corrections.is_empty(),
                corrected_by: direct_corrections,
                corrects_commit: trailers.corrects_commit.clone(),
            },
        });
        chain_index += 1;
    }

    projected.sort_by(|left, right| {
        left.sort_key
            .cmp(&right.sort_key)
            .then_with(|| left.chain_index.cmp(&right.chain_index))
    });
    Ok(projected.into_iter().map(|item| item.entry).collect())
}

fn occurred_at_sort_key(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if let Ok(instant) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(instant.with_timezone(&Utc));
    }
    NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
        .ok()
        .map(|date| date.and_time(NaiveTime::MIN).and_utc())
}

fn oid_key(raw: &str) -> String {
    let trimmed = raw.trim();
    gix::ObjectId::from_hex(trimmed.as_bytes())
        .map(|oid| oid.to_string())
        .unwrap_or_else(|_| trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::ParsedPostingTrailers;

    fn oid(n: u64) -> String {
        format!("{n:040x}")
    }

    fn posting(
        n: u64,
        subject: &str,
        kind: ClinicalKind,
        occurred_at: &str,
        corrects_commit: Option<&str>,
    ) -> MainCommitSummary {
        MainCommitSummary {
            commit_oid: oid(n),
            parent_oids: Vec::new(),
            subject: subject.to_string(),
            raw_message: String::new(),
            trailers: Some(ParsedPostingTrailers {
                kind,
                occurred_at: occurred_at.to_string(),
                corrects_commit: corrects_commit.map(str::to_string),
                confirmed_by: "timeline-tester".to_string(),
                confirmed_at: "2026-12-18T00:00:00Z".to_string(),
                verified_summary: "UNVERIFIED (pass=0, unverified=0, fail=0)".to_string(),
                verified_report_sha256: "test-report-sha".to_string(),
                session_ref: "sess-timeline".to_string(),
            }),
        }
    }

    fn plain(n: u64, subject: &str, occurred_at: &str) -> MainCommitSummary {
        posting(n, subject, ClinicalKind::Visit, occurred_at, None)
    }

    fn correction(n: u64, subject: &str, occurred_at: &str, target: &str) -> MainCommitSummary {
        posting(
            n,
            subject,
            ClinicalKind::Correction,
            occurred_at,
            Some(target),
        )
    }

    fn oids(entries: &[TimelineEntry]) -> Vec<&str> {
        entries
            .iter()
            .map(|entry| entry.commit_oid.as_str())
            .collect()
    }

    #[test]
    fn projects_out_of_order_occurred_at_in_ascending_business_time() {
        let history = vec![
            plain(3, "业务时间最早但过账最新", "2026-12-16T10:00:00Z"),
            plain(2, "业务时间最晚但过账最早", "2026-12-18T10:00:00Z"),
            plain(1, "业务时间居中", "2026-12-17T10:00:00Z"),
        ];
        let timeline = project_timeline(&history).unwrap();
        assert_eq!(
            timeline
                .iter()
                .map(|e| e.subject.as_str())
                .collect::<Vec<_>>(),
            vec![
                "业务时间最早但过账最新",
                "业务时间居中",
                "业务时间最晚但过账最早"
            ]
        );
        assert_eq!(oids(&timeline), vec![oid(3), oid(1), oid(2)]);
    }

    #[test]
    fn mixes_date_only_and_rfc3339_by_normalized_instant_and_keeps_raw_text() {
        let history = vec![
            plain(2, "负时区跨日", "2026-12-15T20:00:00-05:00"),
            plain(4, "UTC 后段", "2026-12-16T01:30:00Z"),
            plain(3, "正时区凌晨", "2026-12-16T08:30:00+08:00"),
            plain(1, "date-only 零点", "2026-12-16"),
        ];
        let timeline = project_timeline(&history).unwrap();
        assert_eq!(oids(&timeline), vec![oid(1), oid(3), oid(2), oid(4)]);
        assert_eq!(timeline[0].occurred_at, "2026-12-16");
        assert_eq!(timeline[2].occurred_at, "2026-12-15T20:00:00-05:00");
    }

    #[test]
    fn equal_instants_tie_break_by_old_to_new_first_parent_chain() {
        // The helper's input is newest-first, so reversing yields chain order 1, 2, 3.
        let history = vec![
            plain(3, "最新过账", "2026-12-16"),
            plain(2, "中间过账", "2026-12-15T19:00:00-05:00"),
            plain(1, "最早过账", "2026-12-16T08:00:00+08:00"),
        ];
        let timeline = project_timeline(&history).unwrap();
        assert_eq!(oids(&timeline), vec![oid(1), oid(2), oid(3)]);
        assert_eq!(timeline[0].occurred_at, "2026-12-16T08:00:00+08:00");
        assert_eq!(timeline[1].occurred_at, "2026-12-15T19:00:00-05:00");
        assert_eq!(timeline[2].occurred_at, "2026-12-16");
    }

    #[test]
    fn marks_direct_correction_targets_and_keeps_the_correction_effective() {
        let history = vec![
            correction(3, "第二次直接冲正", "2026-12-18T10:00:00Z", &oid(1)),
            correction(2, "第一次直接冲正", "2026-12-17T10:00:00Z", &oid(1)),
            plain(1, "原记录", "2026-12-16T10:00:00Z"),
        ];
        let timeline = project_timeline(&history).unwrap();
        assert_eq!(timeline.len(), 3);

        let original = &timeline[0];
        assert_eq!(original.commit_oid, oid(1));
        assert!(!original.effective);
        assert_eq!(original.corrected_by, vec![oid(2), oid(3)]);
        assert_eq!(original.corrects_commit, None);

        for (entry, n) in timeline[1..].iter().zip([2, 3]) {
            assert_eq!(entry.kind, ClinicalKind::Correction);
            assert!(entry.effective);
            assert!(entry.corrected_by.is_empty());
            assert_eq!(entry.corrects_commit.as_deref(), Some(oid(1).as_str()));
            assert_eq!(entry.commit_oid, oid(n));
        }
    }

    #[test]
    fn correction_can_itself_be_corrected_without_restoring_the_original() {
        let history = vec![
            correction(3, "指向冲正记录的冲正", "2026-12-18T10:00:00Z", &oid(2)),
            correction(2, "冲正原记录", "2026-12-17T10:00:00Z", &oid(1)),
            plain(1, "原记录", "2026-12-16T10:00:00Z"),
        ];
        let timeline = project_timeline(&history).unwrap();

        assert!(!timeline[0].effective);
        assert_eq!(timeline[0].corrected_by, vec![oid(2)]);
        assert!(!timeline[1].effective);
        assert_eq!(timeline[1].corrected_by, vec![oid(3)]);
        assert_eq!(
            timeline[1].corrects_commit.as_deref(),
            Some(oid(1).as_str())
        );
        assert!(timeline[2].effective);
        assert!(timeline[2].corrected_by.is_empty());
        assert_eq!(
            timeline[2].corrects_commit.as_deref(),
            Some(oid(2).as_str())
        );
    }

    #[test]
    fn skips_commits_without_posting_trailers_including_the_root() {
        let history = vec![
            correction(3, "有效冲正", "2026-12-18T10:00:00Z", &oid(2)),
            plain(2, "过账记录", "2026-12-17T10:00:00Z"),
            MainCommitSummary {
                commit_oid: oid(1),
                parent_oids: Vec::new(),
                subject: "Initialize clinical case ledger".to_string(),
                raw_message: "Initialize clinical case ledger".to_string(),
                trailers: None,
            },
        ];
        let timeline = project_timeline(&history).unwrap();
        assert_eq!(oids(&timeline), vec![oid(2), oid(3)]);
        assert!(timeline.iter().all(|entry| entry.commit_oid != oid(1)));
    }

    #[test]
    fn matches_corrects_commit_by_oid_identity_and_preserves_raw_trailer_value() {
        let raw_target = oid(1).to_ascii_uppercase();
        let history = vec![
            correction(2, "大写 OID 引用", "2026-12-17T10:00:00Z", &raw_target),
            plain(1, "原记录", "2026-12-16T10:00:00Z"),
        ];
        let timeline = project_timeline(&history).unwrap();
        assert!(!timeline[0].effective);
        assert_eq!(timeline[0].corrected_by, vec![oid(2)]);
        assert_eq!(
            timeline[1].corrects_commit.as_deref(),
            Some(raw_target.as_str())
        );
    }
}
