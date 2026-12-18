use regex::{Regex, RegexBuilder};

#[derive(Debug)]
pub(crate) enum TextMatcherError {
    EmptyQuery,
    InvalidRegex(regex::Error),
}

pub(crate) enum TextMatcher {
    Regex(Regex),
    LiteralSensitive(String),
    LiteralInsensitive(String),
}

impl TextMatcher {
    pub(crate) fn new(
        query: &str,
        is_regex: bool,
        case_sensitive: bool,
    ) -> Result<Self, TextMatcherError> {
        if query.is_empty() {
            return Err(TextMatcherError::EmptyQuery);
        }
        if is_regex {
            let re = RegexBuilder::new(query)
                .case_insensitive(!case_sensitive)
                .build()
                .map_err(TextMatcherError::InvalidRegex)?;
            Ok(Self::Regex(re))
        } else if case_sensitive {
            Ok(Self::LiteralSensitive(query.to_string()))
        } else {
            Ok(Self::LiteralInsensitive(query.to_lowercase()))
        }
    }

    /// Returns the character-index range `(start_char, end_char)` of the first match in `line`.
    pub(crate) fn find_match_char_range(&self, line: &str) -> Option<(usize, usize)> {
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

pub(crate) fn excerpt_long_line(
    line: &str,
    match_char_range: Option<(usize, usize)>,
    max_chars: usize,
    read_hint: &str,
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
    format!(
        "{prefix}{body}{suffix}（该行共 {total} 字，已截取命中附近片段，完整原文请用 {read_hint}）"
    )
}

pub(crate) fn format_snippet(
    lines: &[&str],
    match_idx: usize,
    radius: usize,
    match_char_range: Option<(usize, usize)>,
    line_max_chars: usize,
    context_line_max_chars: usize,
    read_hint: &str,
) -> String {
    let start = match_idx.saturating_sub(radius);
    let end = (match_idx + radius + 1).min(lines.len());
    let mut out = Vec::with_capacity(end - start);
    for (i, line) in lines.iter().enumerate().take(end).skip(start) {
        let marker = if i == match_idx { ">" } else { " " };
        let rendered = if i == match_idx {
            excerpt_long_line(line, match_char_range, line_max_chars, read_hint)
        } else {
            excerpt_long_line(line, None, context_line_max_chars, read_hint)
        };
        out.push(format!("{marker} {}: {}", i + 1, rendered));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matcher_new_rejects_empty_query_and_invalid_regex() {
        assert!(matches!(
            TextMatcher::new("", false, false),
            Err(TextMatcherError::EmptyQuery)
        ));
        assert!(matches!(
            TextMatcher::new("", true, true),
            Err(TextMatcherError::EmptyQuery)
        ));
        assert!(matches!(
            TextMatcher::new("[unclosed", true, false),
            Err(TextMatcherError::InvalidRegex(_))
        ));
    }

    #[test]
    fn find_match_char_range_covers_literal_unicode_and_regex() {
        let line = "患者测得 HbA1c 为 7.2%，血清 TNF-Α 升高";

        let sensitive = TextMatcher::new("HbA1c", false, true).unwrap();
        assert_eq!(sensitive.find_match_char_range(line), Some((5, 10)));
        assert_eq!(
            TextMatcher::new("hba1c", false, true)
                .unwrap()
                .find_match_char_range(line),
            None
        );

        let insensitive = TextMatcher::new("hba1c", false, false).unwrap();
        assert_eq!(insensitive.find_match_char_range(line), Some((5, 10)));

        let greek = TextMatcher::new("α", false, false).unwrap();
        let greek_pos = line.chars().position(|c| c == 'Α').unwrap();
        assert_eq!(
            greek.find_match_char_range(line),
            Some((greek_pos, greek_pos + 1))
        );

        let regex = TextMatcher::new(r"tnf-α\s+升高", true, false).unwrap();
        let tnf_pos = line.chars().position(|c| c == 'T').unwrap();
        assert_eq!(
            regex.find_match_char_range(line),
            Some((tnf_pos, tnf_pos + 8))
        );
    }

    #[test]
    fn excerpt_long_line_handles_short_head_mid_tail_long_match_none_and_hints() {
        assert_eq!(
            excerpt_long_line("短行原文", Some((0, 2)), 10, "read_source"),
            "短行原文"
        );

        let line = "0123456789abcdefghij0123456789"; // 30 chars
        assert_eq!(
            excerpt_long_line(line, Some((1, 4)), 10, "read_source"),
            "0123456789…（该行共 30 字，已截取命中附近片段，完整原文请用 read_source）"
        );
        assert_eq!(
            excerpt_long_line(line, Some((12, 16)), 10, "read_source"),
            "…9abcdefghi…（该行共 30 字，已截取命中附近片段，完整原文请用 read_source）"
        );
        let case_hint = r#"case_read(action="read_file", path="visits/v1.md")"#;
        assert_eq!(
            excerpt_long_line(line, Some((26, 29)), 10, case_hint),
            r#"…0123456789（该行共 30 字，已截取命中附近片段，完整原文请用 case_read(action="read_file", path="visits/v1.md")）"#
        );

        assert_eq!(
            excerpt_long_line(line, Some((5, 20)), 8, "read_source"),
            "…56789abc…（该行共 30 字，已截取命中附近片段，完整原文请用 read_source）"
        );

        assert_eq!(
            excerpt_long_line(line, None, 6, case_hint),
            r#"012345…（该行共 30 字，已截取命中附近片段，完整原文请用 case_read(action="read_file", path="visits/v1.md")）"#
        );
    }

    #[test]
    fn format_snippet_marks_match_and_truncates_context_lines_independently() {
        let lines = [
            "上一行是很长的上下文内容0123456789",
            "命中行包含目标关键词KEY以及后续字符",
            "下一行也是很长的上下文内容abcdefghij",
        ];
        let snippet = format_snippet(&lines, 1, 1, Some((10, 13)), 50, 8, "read_source");
        assert_eq!(
            snippet,
            concat!(
                "  1: 上一行是很长的上…（该行共 22 字，已截取命中附近片段，完整原文请用 read_source）\n",
                "> 2: 命中行包含目标关键词KEY以及后续字符\n",
                "  3: 下一行也是很长的…（该行共 23 字，已截取命中附近片段，完整原文请用 read_source）",
            )
        );
    }
}
