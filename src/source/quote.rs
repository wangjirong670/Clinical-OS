use serde::{Deserialize, Serialize};

use crate::ledger::verify_model::CheckStatus;

use super::SourceRoot;

const CONTEXT_LINES: usize = 3;

/// Mismatch diagnostic hint when `verify_quote` returns `CheckStatus::Fail`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteMismatchHint {
    pub best_match_line: usize,
    pub matched_prefix_chars: usize,
    pub expected_snippet: String,
    pub actual_snippet: String,
}

/// Result of deterministic quote verification against a read-only source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteVerification {
    pub status: CheckStatus,
    pub rel_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_before: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_after: Vec<String>,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mismatch_hint: Option<QuoteMismatchHint>,
}

impl QuoteVerification {
    /// Format `context_before` + `matched_lines` + `context_after` with 1-based line numbers
    /// for zero-cost UI inspection (anti green-light numbness, INVARIANTS.md).
    pub fn format_context_excerpt(&self) -> Option<String> {
        let start = self.start_line?;
        if self.matched_lines.is_empty() {
            return None;
        }
        let mut out = Vec::new();
        let before_start = start.saturating_sub(self.context_before.len());
        for (i, line) in self.context_before.iter().enumerate() {
            out.push(format!("  {}: {}", before_start + i, line));
        }
        for (i, line) in self.matched_lines.iter().enumerate() {
            out.push(format!("> {}: {}", start + i, line));
        }
        let after_start = start + self.matched_lines.len();
        for (i, line) in self.context_after.iter().enumerate() {
            out.push(format!("  {}: {}", after_start + i, line));
        }
        Some(out.join("\n"))
    }
}

/// Verify `quote` against `rel_path` in `source_root` using ultra-thin normalization ONLY (Tier 2 #20).
///
/// - Missing/unreadable/undecodable file OR live `sha256 != expected_sha256` -> `Unverified` (never fail-open).
/// - Ultra-thin normalization: strip leading UTF-8 BOM, normalize `\r\n`/`\r` -> `\n`, collapse hard
///   line-breaks and consecutive ASCII/Unicode whitespace into a single ASCII `' '` and trim.
/// - Strictly forbidden (#21 [DO NOT DO]): never normalize fullwidth/halfwidth, smart/straight quotes,
///   Unicode dashes, punctuation, or CJK compatibility characters.
pub fn verify_quote(
    source_root: &SourceRoot,
    rel_path: &str,
    quote: &str,
    expected_sha256: Option<&str>,
) -> QuoteVerification {
    let decoded = match source_root.read_decoded(rel_path) {
        Ok(file) => file,
        Err(err) => {
            return QuoteVerification {
                status: CheckStatus::Unverified,
                rel_path: rel_path.to_string(),
                source_sha256: None,
                start_line: None,
                end_line: None,
                context_before: Vec::new(),
                matched_lines: Vec::new(),
                context_after: Vec::new(),
                detail: format!("无法读取或解码源文件 '{rel_path}': {err}"),
                mismatch_hint: None,
            };
        }
    };

    if let Some(expected) = expected_sha256 {
        if !decoded.sha256.eq_ignore_ascii_case(expected.trim()) {
            return QuoteVerification {
                status: CheckStatus::Unverified,
                rel_path: decoded.rel_path,
                source_sha256: Some(decoded.sha256.clone()),
                start_line: None,
                end_line: None,
                context_before: Vec::new(),
                matched_lines: Vec::new(),
                context_after: Vec::new(),
                detail: format!(
                    "源文件实时 sha256 已变更（预期={}, 当前={}），原引文校验失效",
                    expected.trim(),
                    decoded.sha256
                ),
                mismatch_hint: None,
            };
        }
    }

    let norm_quote = normalize_quote_thin(quote);
    if norm_quote.is_empty() {
        return QuoteVerification {
            status: CheckStatus::Fail,
            rel_path: decoded.rel_path,
            source_sha256: Some(decoded.sha256),
            start_line: None,
            end_line: None,
            context_before: Vec::new(),
            matched_lines: Vec::new(),
            context_after: Vec::new(),
            detail: "引文为空或仅含空白字符，无法核验".to_string(),
            mismatch_hint: None,
        };
    }

    let source_eol_normalized = normalize_line_endings_and_bom(&decoded.text);
    let raw_lines: Vec<&str> = if source_eol_normalized.is_empty() {
        Vec::new()
    } else {
        source_eol_normalized.split('\n').collect()
    };

    let norm_source = normalize_lines_with_map(&raw_lines);

    if let Some(byte_start) = norm_source.text.find(&norm_quote) {
        let start_char_idx = norm_source.text[..byte_start].chars().count();
        let quote_char_len = norm_quote.chars().count();
        let end_char_idx = start_char_idx + quote_char_len - 1;

        let start_line = norm_source.char_lines[start_char_idx];
        let end_line = norm_source.char_lines[end_char_idx];

        let before_start_idx = (start_line - 1).saturating_sub(CONTEXT_LINES);
        let context_before = raw_lines[before_start_idx..(start_line - 1)]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let matched_lines = raw_lines[(start_line - 1)..end_line]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let after_end_idx = (end_line + CONTEXT_LINES).min(raw_lines.len());
        let context_after = raw_lines[end_line..after_end_idx]
            .iter()
            .map(|s| (*s).to_string())
            .collect();

        return QuoteVerification {
            status: CheckStatus::Pass,
            rel_path: decoded.rel_path.clone(),
            source_sha256: Some(decoded.sha256),
            start_line: Some(start_line),
            end_line: Some(end_line),
            context_before,
            matched_lines,
            context_after,
            detail: format!(
                "引文核验通过：匹配 '{}' 第 {}-{} 行",
                decoded.rel_path, start_line, end_line
            ),
            mismatch_hint: None,
        };
    }

    let hint = compute_mismatch_hint(&norm_source, &norm_quote);
    let detail = match &hint {
        Some(h) if h.matched_prefix_chars > 0 => format!(
            "引文与源文件 '{}' 不符：第 {} 行附近最长匹配 {} 个字符后出现差异（引文='{}' vs 原文='{}'）；请调用 read_source 拷贝精确原文重验",
            decoded.rel_path,
            h.best_match_line,
            h.matched_prefix_chars,
            h.expected_snippet,
            h.actual_snippet
        ),
        _ => format!(
            "引文未在源文件 '{}' 中找到匹配（不做全半角/标点/兼容字宽松折算）；请调用 read_source 拷贝精确原文重验",
            decoded.rel_path
        ),
    };

    QuoteVerification {
        status: CheckStatus::Fail,
        rel_path: decoded.rel_path,
        source_sha256: Some(decoded.sha256),
        start_line: None,
        end_line: None,
        context_before: Vec::new(),
        matched_lines: Vec::new(),
        context_after: Vec::new(),
        detail,
        mismatch_hint: hint,
    }
}

struct NormalizedSource {
    text: String,
    chars: Vec<char>,
    char_lines: Vec<usize>, // 1-based line number per char in `chars`
}

fn normalize_line_endings_and_bom(input: &str) -> String {
    let stripped = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    if stripped.contains('\r') {
        stripped.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        stripped.to_string()
    }
}

/// Ultra-thin normalization for quote strings (Tier 2 #20 ONLY).
pub(crate) fn normalize_quote_thin(input: &str) -> String {
    let normalized = normalize_line_endings_and_bom(input);
    let mut out = String::with_capacity(normalized.len());
    let mut pending_space = false;

    for ch in normalized.chars() {
        if ch == '\n' || ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }

    out
}

fn normalize_lines_with_map(raw_lines: &[&str]) -> NormalizedSource {
    let mut text = String::new();
    let mut chars = Vec::new();
    let mut char_lines = Vec::new();
    let mut pending_space_line: Option<usize> = None;

    for (idx, line) in raw_lines.iter().enumerate() {
        let line_num = idx + 1;
        for ch in line.chars() {
            if ch.is_whitespace() {
                if !chars.is_empty() && pending_space_line.is_none() {
                    pending_space_line = Some(line_num);
                }
            } else {
                if let Some(sp_line) = pending_space_line.take() {
                    text.push(' ');
                    chars.push(' ');
                    char_lines.push(sp_line);
                }
                text.push(ch);
                chars.push(ch);
                char_lines.push(line_num);
            }
        }
        // Hard line break acts as whitespace separator
        if !chars.is_empty() && pending_space_line.is_none() {
            pending_space_line = Some(line_num);
        }
    }

    NormalizedSource {
        text,
        chars,
        char_lines,
    }
}

fn compute_mismatch_hint(
    norm_source: &NormalizedSource,
    norm_quote: &str,
) -> Option<QuoteMismatchHint> {
    let quote_chars: Vec<char> = norm_quote.chars().collect();
    let first = *quote_chars.first()?;
    if norm_source.chars.is_empty() {
        return None;
    }

    let mut best_start = 0usize;
    let mut best_len = 0usize;

    for (i, &ch) in norm_source.chars.iter().enumerate() {
        if ch != first {
            continue;
        }
        let mut matched = 0usize;
        let max_check = quote_chars.len().min(norm_source.chars.len() - i);
        while matched < max_check && norm_source.chars[i + matched] == quote_chars[matched] {
            matched += 1;
        }
        if matched > best_len {
            best_len = matched;
            best_start = i;
        }
    }

    if best_len == 0 {
        return None;
    }

    let diverge_source_idx = (best_start + best_len).min(norm_source.chars.len());
    let diverge_quote_idx = best_len.min(quote_chars.len());

    let snippet_radius = 12usize;
    let q_lo = diverge_quote_idx.saturating_sub(6);
    let q_hi = (diverge_quote_idx + snippet_radius).min(quote_chars.len());
    let expected_snippet: String = quote_chars[q_lo..q_hi].iter().collect();

    let s_lo = diverge_source_idx.saturating_sub(6);
    let s_hi = (diverge_source_idx + snippet_radius).min(norm_source.chars.len());
    let actual_snippet: String = norm_source.chars[s_lo..s_hi].iter().collect();

    Some(QuoteMismatchHint {
        best_match_line: norm_source.char_lines[best_start],
        matched_prefix_chars: best_len,
        expected_snippet,
        actual_snippet,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use crate::source::compute_sha256_hex;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "clinical-os-quote-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn passes_with_ultra_thin_normalization_and_returns_3_line_context() {
        let dir = temp_dir("pass");
        let content = "\u{FEFF}第1行：前言\r\n第2行：背景\r\n第3行：原则\r\n第4行：氯吡格雷   停药\r\n第5行：通常需  5—7 天。\r\n第6行：补充说明\r\n第7行：注意事项\r\n第8行：结尾\r\n第9行：附录\r\n";
        let path = dir.join("guide.md");
        fs::write(&path, content.as_bytes()).unwrap();
        let sha = compute_sha256_hex(content.as_bytes());

        let root = SourceRoot::new(&dir).unwrap();
        let quote = "\u{FEFF}  第4行：氯吡格雷 停药\n第5行：通常需 5—7 天。  ";
        let res = verify_quote(&root, "guide.md", quote, Some(&sha));

        assert_eq!(res.status, CheckStatus::Pass);
        assert_eq!(res.start_line, Some(4));
        assert_eq!(res.end_line, Some(5));
        assert_eq!(res.context_before.len(), 3);
        assert_eq!(res.context_before[0], "第1行：前言");
        assert_eq!(res.matched_lines, vec!["第4行：氯吡格雷   停药", "第5行：通常需  5—7 天。"]);
        assert_eq!(res.context_after.len(), 3);
        assert_eq!(res.context_after[2], "第8行：结尾");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn forbids_aggressive_normalization_tier2_21() {
        let dir = temp_dir("strict");
        let content = "标准文本：剂量（5mg），禁止“擅自”加量—切记。\n";
        fs::write(dir.join("strict.md"), content.as_bytes()).unwrap();
        let root = SourceRoot::new(&dir).unwrap();

        // 1. Fullwidth <-> halfwidth punctuation / parens -> MUST FAIL
        let halfwidth = verify_quote(
            &root,
            "strict.md",
            "标准文本:剂量(5mg),禁止“擅自”加量—切记。",
            None,
        );
        assert_eq!(halfwidth.status, CheckStatus::Fail);
        assert!(halfwidth.mismatch_hint.is_some());

        // 2. Smart quotes <-> straight quotes -> MUST FAIL
        let straight_quotes = verify_quote(
            &root,
            "strict.md",
            "标准文本：剂量（5mg），禁止\"擅自\"加量—切记。",
            None,
        );
        assert_eq!(straight_quotes.status, CheckStatus::Fail);

        // 3. Unicode em-dash <-> ASCII hyphen -> MUST FAIL
        let ascii_dash = verify_quote(
            &root,
            "strict.md",
            "标准文本：剂量（5mg），禁止“擅自”加量-切记。",
            None,
        );
        assert_eq!(ascii_dash.status, CheckStatus::Fail);

        // 4. Altered digit -> MUST FAIL
        let altered_digit = verify_quote(
            &root,
            "strict.md",
            "标准文本：剂量（50mg），禁止“擅自”加量—切记。",
            None,
        );
        assert_eq!(altered_digit.status, CheckStatus::Fail);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_or_sha256_mismatch_returns_unverified() {
        let dir = temp_dir("unverified");
        let path = dir.join("source.txt");
        fs::write(&path, "原文内容".as_bytes()).unwrap();
        let root = SourceRoot::new(&dir).unwrap();

        // Missing file -> UNVERIFIED
        let missing = verify_quote(&root, "missing.txt", "原文内容", None);
        assert_eq!(missing.status, CheckStatus::Unverified);

        // Hash mismatch -> UNVERIFIED (even though quote still matches!)
        let stale = verify_quote(
            &root,
            "source.txt",
            "原文内容",
            Some("0000000000000000000000000000000000000000000000000000000000000000"),
        );
        assert_eq!(stale.status, CheckStatus::Unverified);
        assert!(stale.source_sha256.is_some());

        let _ = fs::remove_dir_all(&dir);
    }
}
