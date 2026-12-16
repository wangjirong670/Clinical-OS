use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::{SourceError, SourceRoot};

const DEFAULT_MAX_MATCHES: usize = 20;

/// Maximum character count returned for a single matched line in `search_source`
/// (prevents a single 40KB paragraph line from blowing up context window).
const SEARCH_LINE_MAX_CHARS: usize = 1200;

/// Maximum character count returned for adjacent context lines inside `snippet`.
const SEARCH_CONTEXT_LINE_MAX_CHARS: usize = 160;

/// Maximum total payload text bytes returned by a single `search_source` call (24 KiB).
pub const SEARCH_SOURCE_MAX_BYTES: usize = 24 * 1024;

/// Options for full-text read-only source search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchOptions {
    pub query: String,
    #[serde(default)]
    pub is_regex: bool,
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
    #[serde(default = "default_max_matches")]
    pub max_matches: usize,
}

impl SearchOptions {
    pub fn literal(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            is_regex: false,
            case_sensitive: false,
            rel_path: None,
            max_matches: DEFAULT_MAX_MATCHES,
        }
    }
}

const fn default_max_matches() -> usize {
    DEFAULT_MAX_MATCHES
}

/// A single matching line with surrounding context and live disk SHA-256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    pub rel_path: String,
    pub line_number: usize,
    pub line: String,
    pub snippet: String,
    pub sha256: String,
}

/// Structured result of `search_source`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub matches: Vec<SearchMatch>,
    pub truncated: bool,
    pub files_searched: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Error)]
pub enum SearchError {
    #[error("检索关键词不能为空")]
    EmptyQuery,

    #[error("正则表达式无效: {0}")]
    InvalidRegex(#[from] regex::Error),

    #[error(transparent)]
    Source(#[from] SourceError),
}

enum Matcher {
    Regex(Regex),
    LiteralSensitive(String),
    LiteralInsensitive(String),
}

impl Matcher {
    fn from_options(opts: &SearchOptions) -> Result<Self, SearchError> {
        if opts.query.is_empty() {
            return Err(SearchError::EmptyQuery);
        }
        if opts.is_regex {
            let re = RegexBuilder::new(&opts.query)
                .case_insensitive(!opts.case_sensitive)
                .build()?;
            Ok(Self::Regex(re))
        } else if opts.case_sensitive {
            Ok(Self::LiteralSensitive(opts.query.clone()))
        } else {
            Ok(Self::LiteralInsensitive(opts.query.to_lowercase()))
        }
    }

    /// Returns the character-index range `(start_char, end_char)` of the first match in `line`.
    fn find_match_char_range(&self, line: &str) -> Option<(usize, usize)> {
        match self {
            Self::Regex(re) => {
                let m = re.find(line)?;
                let start = line[..m.start()].chars().count();
                let len = line[m.start()..m.end()].chars().count();
                Some((start, start + len))
            }
            Self::LiteralSensitive(q) => {
                let byte_idx = line.find(q.as_str())?;
                let start = line[..byte_idx].chars().count();
                let len = q.chars().count();
                Some((start, start + len))
            }
            Self::LiteralInsensitive(q_lower) => {
                let lower_line = line.to_lowercase();
                let byte_idx = lower_line.find(q_lower.as_str())?;
                let start = lower_line[..byte_idx].chars().count();
                let len = q_lower.chars().count();
                Some((start, start + len))
            }
        }
    }
}

/// Full-text read-only search across `.txt`/`.md` files in `SourceRoot`.
///
/// No medical glossary or synonym expansion is performed; recall belongs to the model.
pub fn search_source(
    source_root: &SourceRoot,
    opts: &SearchOptions,
) -> Result<SearchResult, SearchError> {
    let matcher = Matcher::from_options(opts)?;
    let max_matches = opts.max_matches.max(1);

    let target_files = match opts.rel_path.as_deref() {
        Some(rel) => vec![source_root.resolve_path(rel)?.rel_path],
        None => source_root.list_text_files()?,
    };

    let explicit_filter = opts.rel_path.is_some();
    let mut matches = Vec::new();
    let mut truncated = false;
    let mut files_searched = 0usize;
    let mut accumulated_bytes = 0usize;

    for rel in target_files {
        let decoded = match source_root.read_decoded(&rel) {
            Ok(f) => f,
            Err(err) => {
                if explicit_filter {
                    return Err(SearchError::Source(err));
                }
                tracing::warn!(rel_path = %rel, error = %err, "跳过无法解码的源文件");
                continue;
            }
        };

        files_searched += 1;
        let normalized_eol = if decoded.text.contains('\r') {
            Some(decoded.text.replace("\r\n", "\n").replace('\r', "\n"))
        } else {
            None
        };
        let text_ref = normalized_eol.as_deref().unwrap_or(&decoded.text);
        let lines: Vec<&str> = if text_ref.is_empty() {
            Vec::new()
        } else {
            text_ref.split('\n').collect()
        };

        for (idx, line) in lines.iter().enumerate() {
            if let Some(match_range) = matcher.find_match_char_range(line) {
                let bounded_line = excerpt_long_line(line, Some(match_range), SEARCH_LINE_MAX_CHARS);
                let snippet = format_snippet(&lines, idx, 1, Some(match_range));
                let item_bytes = decoded.rel_path.len()
                    + bounded_line.len()
                    + snippet.len()
                    + decoded.sha256.len();
                if matches.len() >= max_matches
                    || (!matches.is_empty()
                        && accumulated_bytes.saturating_add(item_bytes) > SEARCH_SOURCE_MAX_BYTES)
                {
                    truncated = true;
                    break;
                }
                accumulated_bytes = accumulated_bytes.saturating_add(item_bytes);
                matches.push(SearchMatch {
                    rel_path: decoded.rel_path.clone(),
                    line_number: idx + 1,
                    line: bounded_line,
                    snippet,
                    sha256: decoded.sha256.clone(),
                });
            }
        }

        if truncated {
            break;
        }
    }

    let hint = if truncated {
        Some(format!(
            "检索结果已达单次返回上限（已返回 {} 条，共约 {} 字节）；请缩小关键词、使用正则或传入 rel_path 限定单个源文件。",
            matches.len(),
            accumulated_bytes
        ))
    } else {
        None
    };

    Ok(SearchResult {
        matches,
        truncated,
        files_searched,
        hint,
    })
}

fn excerpt_long_line(
    line: &str,
    match_char_range: Option<(usize, usize)>,
    max_chars: usize,
) -> String {
    let chars: Vec<char> = line.chars().collect();
    let total = chars.len();
    if total <= max_chars {
        return line.to_string();
    }

    let (win_start, win_end) = match match_char_range {
        Some((m_start, m_end)) => {
            let clamped_start = m_start.min(total);
            let clamped_end = m_end.min(total).max(clamped_start);
            let match_len = clamped_end - clamped_start;
            if match_len >= max_chars {
                (clamped_start, (clamped_start + max_chars).min(total))
            } else {
                let pad = (max_chars - match_len) / 2;
                let mut start = clamped_start.saturating_sub(pad);
                let mut end = (start + max_chars).min(total);
                if end - start < max_chars {
                    start = end.saturating_sub(max_chars);
                }
                end = (start + max_chars).min(total);
                (start, end)
            }
        }
        None => (0, max_chars.min(total)),
    };

    let prefix = if win_start > 0 { "…" } else { "" };
    let suffix = if win_end < total { "…" } else { "" };
    let body: String = chars[win_start..win_end].iter().collect();
    format!("{prefix}{body}{suffix}（该行共 {total} 字，已截取命中附近片段，完整原文请用 read_source）")
}

fn format_snippet(
    lines: &[&str],
    match_idx: usize,
    radius: usize,
    match_char_range: Option<(usize, usize)>,
) -> String {
    let start = match_idx.saturating_sub(radius);
    let end = (match_idx + radius + 1).min(lines.len());
    let mut out = Vec::with_capacity(end - start);
    for (i, line) in lines.iter().enumerate().take(end).skip(start) {
        let marker = if i == match_idx { ">" } else { " " };
        let rendered = if i == match_idx {
            excerpt_long_line(line, match_char_range, SEARCH_LINE_MAX_CHARS)
        } else {
            excerpt_long_line(line, None, SEARCH_CONTEXT_LINE_MAX_CHARS)
        };
        out.push(format!("{marker} {}: {}", i + 1, rendered));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "clinical-os-search-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn literal_and_regex_search_with_filter_and_cap() {
        let dir = temp_dir("basic");
        fs::write(
            dir.join("a.md"),
            "第一行：氯吡格雷停药\n第二行：washout 5-7 days\n第三行：end\n",
        )
        .unwrap();
        fs::write(
            dir.join("b.txt"),
            "Washout period is 5 to 7 days.\nAnother washout line.\n",
        )
        .unwrap();

        let root = SourceRoot::new(&dir).unwrap();

        // Case-insensitive literal across all files
        let res = search_source(&root, &SearchOptions::literal("WASHOUT")).unwrap();
        assert_eq!(res.matches.len(), 3);
        assert!(!res.truncated);
        assert_eq!(res.files_searched, 2);

        // Case-sensitive literal
        let res_cs = search_source(
            &root,
            &SearchOptions {
                query: "Washout".to_string(),
                is_regex: false,
                case_sensitive: true,
                rel_path: None,
                max_matches: 10,
            },
        )
        .unwrap();
        assert_eq!(res_cs.matches.len(), 1);
        assert_eq!(res_cs.matches[0].rel_path, "b.txt");
        assert_eq!(res_cs.matches[0].line_number, 1);

        // Regex + rel_path filter + max_matches cap
        let res_re = search_source(
            &root,
            &SearchOptions {
                query: r"\d+-\d+\s+days".to_string(),
                is_regex: true,
                case_sensitive: false,
                rel_path: Some("a.md".to_string()),
                max_matches: 1,
            },
        )
        .unwrap();
        assert_eq!(res_re.matches.len(), 1);
        assert_eq!(res_re.matches[0].rel_path, "a.md");
        assert_eq!(res_re.matches[0].line_number, 2);
        assert!(res_re.matches[0].snippet.contains("> 2: 第二行：washout 5-7 days"));

        // Cap truncation
        let res_cap = search_source(
            &root,
            &SearchOptions {
                query: "washout".to_string(),
                is_regex: false,
                case_sensitive: false,
                rel_path: None,
                max_matches: 2,
            },
        )
        .unwrap();
        assert_eq!(res_cap.matches.len(), 2);
        assert!(res_cap.truncated);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_empty_query_and_bad_regex() {
        let dir = temp_dir("errors");
        let root = SourceRoot::new(&dir).unwrap();

        assert!(matches!(
            search_source(&root, &SearchOptions::literal("")),
            Err(SearchError::EmptyQuery)
        ));
        assert!(matches!(
            search_source(
                &root,
                &SearchOptions {
                    query: "[unclosed".to_string(),
                    is_regex: true,
                    case_sensitive: false,
                    rel_path: None,
                    max_matches: 10,
                }
            ),
            Err(SearchError::InvalidRegex(_))
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_single_line_is_windowed_around_match_instead_of_dumping_entire_line() {
        let dir = temp_dir("long_line");
        let filler_a = "经络腧穴铺垫文本。".repeat(300);
        let filler_b = "后续针刺补充说明。".repeat(300);
        let huge_line = format!("{filler_a}风池深部中间为延髓必须严格掌握针刺角度{filler_b}");
        fs::write(dir.join("acupoints.md"), format!("首行标题\n{huge_line}\n末行\n")).unwrap();

        let root = SourceRoot::new(&dir).unwrap();
        let res = search_source(&root, &SearchOptions::literal("延髓")).unwrap();
        assert_eq!(res.matches.len(), 1);
        let m = &res.matches[0];
        assert!(m.line.contains("风池深部中间为延髓"));
        assert!(m.line.contains("已截取命中附近片段"));
        assert!(
            m.line.len() <= 4096 && m.snippet.len() <= 4500 && m.line.len() < huge_line.len(),
            "single long line must stay bounded, got line={}B snippet={}B",
            m.line.len(),
            m.snippet.len()
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
