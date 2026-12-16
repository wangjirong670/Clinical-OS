/// Output segment emitted by [`ThinkTagParser`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThinkSegment {
    Reasoning(String),
    Content(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParserState {
    Content,
    Reasoning,
}

/// Streaming finite-state parser separating inline reasoning tags (e.g. `<think>...</think>`)
/// from normal content across arbitrary chunk boundaries.
#[derive(Debug, Clone)]
pub struct ThinkTagParser {
    open_tag: String,
    close_tag: String,
    state: ParserState,
    tail: String,
}

impl Default for ThinkTagParser {
    fn default() -> Self {
        Self::new()
    }
}

impl ThinkTagParser {
    /// Creates a parser using the default `<think>` and `</think>` tags.
    pub fn new() -> Self {
        Self::with_tags("<think>", "</think>")
    }

    /// Creates a parser with custom opening and closing tags (e.g. `<thought>` / `</thought>`).
    pub fn with_tags(open_tag: impl Into<String>, close_tag: impl Into<String>) -> Self {
        Self {
            open_tag: open_tag.into(),
            close_tag: close_tag.into(),
            state: ParserState::Content,
            tail: String::new(),
        }
    }

    /// Feeds the next UTF-8 text chunk and emits all finalized [`ThinkSegment`] values.
    pub fn push_str(&mut self, input: &str) -> Vec<ThinkSegment> {
        if input.is_empty() {
            return Vec::new();
        }

        if self.open_tag.is_empty() || self.close_tag.is_empty() {
            return vec![ThinkSegment::Content(input.to_owned())];
        }

        let mut work = std::mem::take(&mut self.tail);
        work.push_str(input);

        let mut segments = Vec::new();
        let mut pos = 0;

        while pos < work.len() {
            let remaining = &work[pos..];
            let target_tag = match self.state {
                ParserState::Content => &self.open_tag,
                ParserState::Reasoning => &self.close_tag,
            };

            if let Some(idx) = remaining.find(target_tag.as_str()) {
                Self::push_segment(&mut segments, self.state, &remaining[..idx]);
                pos += idx + target_tag.len();
                self.state = match self.state {
                    ParserState::Content => ParserState::Reasoning,
                    ParserState::Reasoning => ParserState::Content,
                };
            } else {
                let keep = Self::longest_suffix_prefix_len(remaining, target_tag);
                let safe_len = remaining.len() - keep;
                Self::push_segment(&mut segments, self.state, &remaining[..safe_len]);
                self.tail.push_str(&remaining[safe_len..]);
                break;
            }
        }

        segments
    }

    /// Flushes any retained tail at EOF:
    /// - Partial open tag in `Content` state is emitted as `Content`.
    /// - Unclosed reasoning block in `Reasoning` state auto-closes and flushes as `Reasoning`.
    pub fn finish(&mut self) -> Vec<ThinkSegment> {
        let mut segments = Vec::new();
        let tail = std::mem::take(&mut self.tail);
        Self::push_segment(&mut segments, self.state, &tail);
        self.state = ParserState::Content;
        segments
    }

    fn push_segment(out: &mut Vec<ThinkSegment>, state: ParserState, text: &str) {
        if text.is_empty() {
            return;
        }
        match (out.last_mut(), state) {
            (Some(ThinkSegment::Content(prev)), ParserState::Content)
            | (Some(ThinkSegment::Reasoning(prev)), ParserState::Reasoning) => {
                prev.push_str(text);
            }
            (_, ParserState::Content) => out.push(ThinkSegment::Content(text.to_owned())),
            (_, ParserState::Reasoning) => out.push(ThinkSegment::Reasoning(text.to_owned())),
        }
    }

    fn longest_suffix_prefix_len(text: &str, pattern: &str) -> usize {
        let max_len = text.len().min(pattern.len().saturating_sub(1));
        for (idx, _) in pattern.char_indices().rev() {
            if idx > 0 && idx <= max_len && text.ends_with(&pattern[..idx]) {
                return idx;
            }
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_stream(parser: &mut ThinkTagParser, chunks: &[&str]) -> Vec<ThinkSegment> {
        let mut all = Vec::new();
        for chunk in chunks {
            for seg in parser.push_str(chunk) {
                merge_into(&mut all, seg);
            }
        }
        for seg in parser.finish() {
            merge_into(&mut all, seg);
        }
        all
    }

    fn merge_into(out: &mut Vec<ThinkSegment>, seg: ThinkSegment) {
        match (out.last_mut(), &seg) {
            (Some(ThinkSegment::Content(prev)), ThinkSegment::Content(next))
            | (Some(ThinkSegment::Reasoning(prev)), ThinkSegment::Reasoning(next)) => {
                prev.push_str(next);
            }
            _ => out.push(seg),
        }
    }

    // --- ThinkTagParser tests (edge case #12) ---

    #[test]
    fn think_plain_content_without_tags() {
        let mut p = ThinkTagParser::new();
        let res = collect_stream(&mut p, &["临床建议：", "先查血常规。"]);
        assert_eq!(
            res,
            vec![ThinkSegment::Content("临床建议：先查血常规。".into())]
        );
    }

    #[test]
    fn think_single_block_and_cjk_emoji_around_and_inside() {
        let mut p = ThinkTagParser::new();
        let res = collect_stream(
            &mut p,
            &["前导🩺<think>思考过程：辨证为肝郁脾虚🧠</think>结论：建议疏肝健脾。"],
        );
        assert_eq!(
            res,
            vec![
                ThinkSegment::Content("前导🩺".into()),
                ThinkSegment::Reasoning("思考过程：辨证为肝郁脾虚🧠".into()),
                ThinkSegment::Content("结论：建议疏肝健脾。".into()),
            ]
        );
    }

    #[test]
    fn think_tags_split_across_chunks() {
        let mut p = ThinkTagParser::new();
        let res = collect_stream(
            &mut p,
            &["先看", "<thi", "nk>推", "理中</thi", "nk>正", "文"],
        );
        assert_eq!(
            res,
            vec![
                ThinkSegment::Content("先看".into()),
                ThinkSegment::Reasoning("推理中".into()),
                ThinkSegment::Content("正文".into()),
            ]
        );
    }

    #[test]
    fn think_false_start_prefixes_flush_to_content() {
        let mut p = ThinkTagParser::new();
        let out1 = p.push_str("<thi");
        assert!(out1.is_empty());
        let out2 = p.push_str("s is <not> a tag");
        assert_eq!(out2, vec![ThinkSegment::Content("<this is <not> a tag".into())]);
        assert!(p.finish().is_empty());

        // False start followed immediately by real tag
        let mut p2 = ThinkTagParser::new();
        let res = collect_stream(&mut p2, &["a<<", "think>r<", "</think>b"]);
        assert_eq!(
            res,
            vec![
                ThinkSegment::Content("a<".into()),
                ThinkSegment::Reasoning("r<".into()),
                ThinkSegment::Content("b".into()),
            ]
        );
    }

    #[test]
    fn think_empty_custom_tags_do_not_loop_or_drop_text() {
        let mut p = ThinkTagParser::with_tags("", "");
        assert_eq!(
            collect_stream(&mut p, &["hello ", "world"]),
            vec![ThinkSegment::Content("hello world".into())]
        );
    }

    #[test]
    fn think_multiple_blocks_and_empty_block_emit_no_empty_segments() {
        let mut p = ThinkTagParser::new();
        let segs = p.push_str("<think></think>A<think>r1</think><think></think>B<think>r2</think>");
        let mut all = segs;
        all.extend(p.finish());
        assert_eq!(
            all,
            vec![
                ThinkSegment::Content("A".into()),
                ThinkSegment::Reasoning("r1".into()),
                ThinkSegment::Content("B".into()),
                ThinkSegment::Reasoning("r2".into()),
            ]
        );
        for seg in &all {
            match seg {
                ThinkSegment::Reasoning(s) | ThinkSegment::Content(s) => assert!(!s.is_empty()),
            }
        }
    }

    #[test]
    fn think_unclosed_tag_at_eof_auto_closes_as_reasoning() {
        let mut p = ThinkTagParser::new();
        let res = collect_stream(&mut p, &["前缀<think>未闭合的思考</thi"]);
        assert_eq!(
            res,
            vec![
                ThinkSegment::Content("前缀".into()),
                ThinkSegment::Reasoning("未闭合的思考</thi".into()),
            ]
        );
    }

    #[test]
    fn think_partial_open_tag_at_eof_flushes_as_content() {
        let mut p = ThinkTagParser::new();
        let out = p.push_str("结尾出现半个标签<thin");
        assert_eq!(
            out,
            vec![ThinkSegment::Content("结尾出现半个标签".into())]
        );
        let tail = p.finish();
        assert_eq!(tail, vec![ThinkSegment::Content("<thin".into())]);
    }

    #[test]
    fn think_custom_thought_tags() {
        let mut p = ThinkTagParser::with_tags("<thought>", "</thought>");
        let res = collect_stream(
            &mut p,
            &["<thou", "ght>内部推理</thou", "ght>最终答复"],
        );
        assert_eq!(
            res,
            vec![
                ThinkSegment::Reasoning("内部推理".into()),
                ThinkSegment::Content("最终答复".into()),
            ]
        );
    }

    #[test]
    fn think_1_char_chunk_stress_test() {
        let input = "首段🏥<think>第一段思考🧠</think>中间<this>不是标签<think>第二段思考</think>尾段✅<th";
        let mut p = ThinkTagParser::new();
        let mut raw_segments = Vec::new();
        for ch in input.chars() {
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            for seg in p.push_str(s) {
                match &seg {
                    ThinkSegment::Reasoning(t) | ThinkSegment::Content(t) => assert!(!t.is_empty()),
                }
                merge_into(&mut raw_segments, seg);
            }
        }
        for seg in p.finish() {
            match &seg {
                ThinkSegment::Reasoning(t) | ThinkSegment::Content(t) => assert!(!t.is_empty()),
            }
            merge_into(&mut raw_segments, seg);
        }

        assert_eq!(
            raw_segments,
            vec![
                ThinkSegment::Content("首段🏥".into()),
                ThinkSegment::Reasoning("第一段思考🧠".into()),
                ThinkSegment::Content("中间<this>不是标签".into()),
                ThinkSegment::Reasoning("第二段思考".into()),
                ThinkSegment::Content("尾段✅<th".into()),
            ]
        );
    }
}
