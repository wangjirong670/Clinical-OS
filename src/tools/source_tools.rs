use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{Tool, ToolAccess, ToolContext, ToolOutput};
use crate::source::quote::verify_quote;
use crate::source::search::{search_source, SearchOptions};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListSourcesArgs {
    #[serde(default)]
    prefix: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
}

pub struct ListSourcesTool;

impl Tool for ListSourcesTool {
    fn name(&self) -> &str {
        "list_sources"
    }

    fn description(&self) -> &str {
        "只读列举已挂载真源文本文件（主源、命名源、插件源），可按路径前缀或大小写不敏感子串过滤并分页；返回总数、命中数、当前页文件与截断续读提示。"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prefix": { "type": "string", "description": "可选路径前缀过滤，如 plugin:ortho-tcm/ 或 source:books/" },
                "query": { "type": "string", "description": "可选大小写不敏感路径子串过滤" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 100, "description": "每页最多返回文件数（默认 100，clamp 1..=500）" },
                "offset": { "type": "integer", "minimum": 0, "default": 0, "description": "分页偏移（默认 0）" }
            },
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(source_root) = ctx.source_root.as_ref() else {
                return ToolOutput::err("未配置只读源目录（--source-dir、/source add <目录> 或插件 sources/），无法列举源文件；若刚新建或导入专科插件，请先运行 `/clear` 刷新只读真源前缀");
            };
            let parsed: ListSourcesArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("list_sources 参数格式错误: {e}")),
            };
            let all_files = match source_root.list_text_files() {
                Ok(files) => files,
                Err(e) => return ToolOutput::err(format!("list_sources 列举失败: {e}")),
            };
            let total_files = all_files.len();
            let prefix = parsed.prefix.as_deref().unwrap_or("");
            let query_lower = parsed.query.as_ref().map(|q| q.to_lowercase());
            let matched: Vec<String> = all_files
                .into_iter()
                .filter(|path| {
                    path.starts_with(prefix)
                        && query_lower
                            .as_ref()
                            .is_none_or(|q| path.to_lowercase().contains(q))
                })
                .collect();
            let matched_files = matched.len();
            let limit = parsed.limit.unwrap_or(100).clamp(1, 500);
            let offset = parsed.offset.unwrap_or(0);
            let files: Vec<String> = matched.into_iter().skip(offset).take(limit).collect();
            let returned = files.len();
            let truncated = offset.saturating_add(returned) < matched_files;

            let mut out = json!({
                "total_files": total_files,
                "matched_files": matched_files,
                "offset": offset,
                "returned": returned,
                "truncated": truncated,
                "files": files,
            });
            if truncated {
                let next_offset = offset.saturating_add(returned);
                out["hint"] = json!(format!(
                    "已按 offset={offset} 返回 {returned} 个文件，共命中 {matched_files} 个；请传 offset={next_offset} 续读下一页，或用 prefix/query 收窄。"
                ));
            }
            ToolOutput::ok_json(out)
        })
    }
}

#[derive(Debug, Deserialize)]
struct SearchSourceArgs {
    query: String,
    #[serde(default)]
    is_regex: bool,
    #[serde(default)]
    case_sensitive: bool,
    #[serde(default)]
    rel_path: Option<String>,
    #[serde(default)]
    max_matches: Option<usize>,
}

pub struct SearchSourceTool;

impl Tool for SearchSourceTool {
    fn name(&self) -> &str {
        "search_source"
    }

    fn description(&self) -> &str {
        "在只读教材/指南源目录中按子串或正则全文检索（返回相对路径、行号、片段与实时 sha256）。"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "检索关键词或正则表达式" },
                "is_regex": { "type": "boolean", "description": "是否按正则表达式匹配（默认 false）" },
                "case_sensitive": { "type": "boolean", "description": "是否区分大小写（默认 false）" },
                "rel_path": { "type": "string", "description": "可选限定检索的单个源文件相对路径" },
                "max_matches": { "type": "integer", "minimum": 1, "maximum": 100, "description": "最大返回条数（默认 20）" }
            },
            "required": ["query"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(source_root) = ctx.source_root.as_ref() else {
                return ToolOutput::err("未配置只读源目录（--source-dir、/source add <目录> 或插件 sources/），无法检索教材/指南；若刚新建或导入专科插件，请先运行 `/clear` 刷新只读真源前缀");
            };
            let parsed: SearchSourceArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("search_source 参数格式错误: {e}")),
            };
            let opts = SearchOptions {
                query: parsed.query,
                is_regex: parsed.is_regex,
                case_sensitive: parsed.case_sensitive,
                rel_path: parsed.rel_path,
                max_matches: parsed.max_matches.unwrap_or(20).clamp(1, 100),
            };
            match search_source(source_root, &opts) {
                Ok(res) => ToolOutput::ok_json(json!(res)),
                Err(e) => ToolOutput::err(format!("search_source 检索失败: {e}")),
            }
        })
    }
}

#[derive(Debug, Deserialize)]
struct ReadSourceArgs {
    rel_path: String,
    #[serde(default)]
    start_line: Option<usize>,
    #[serde(default)]
    end_line: Option<usize>,
}

pub struct ReadSourceTool;

/// Pure parameter-contract hint for the common mistaken `rel_path` prefixes.
/// It only states the contract; it never strips, rewrites, or retries the path.
fn read_source_path_contract_hint(rel_path: &str) -> String {
    if let Some(rest) = rel_path
        .strip_prefix("primary:")
        .or_else(|| rel_path.strip_prefix("@primary:"))
    {
        return format!("（主只读真源无需 primary: 前缀，请直接传相对路径 \"{rest}\"）");
    }
    if rel_path.starts_with('@') {
        return "（rel_path 无需前导 '@'）".to_string();
    }
    String::new()
}

impl Tool for ReadSourceTool {
    fn name(&self) -> &str {
        "read_source"
    }

    fn description(&self) -> &str {
        "按相对路径与起止行号只读读取教材/指南原文及实时 sha256（单次最多 200 行 / 24 KiB，超出时返回 truncated 与续读 hint；支持 UTF-8/BOM/GBK/UTF-16）。"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "rel_path": { "type": "string", "description": "源文件相对路径" },
                "start_line": { "type": "integer", "minimum": 1, "description": "可选起始行号（1-based）" },
                "end_line": { "type": "integer", "minimum": 1, "description": "可选结束行号（1-based，含）" }
            },
            "required": ["rel_path"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(source_root) = ctx.source_root.as_ref() else {
                return ToolOutput::err("未配置只读源目录（--source-dir、/source add <目录> 或插件 sources/），无法读取源文件；若刚新建或导入专科插件，请先运行 `/clear` 刷新只读真源前缀");
            };
            let parsed: ReadSourceArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("read_source 参数格式错误: {e}")),
            };
            match source_root.read_lines(&parsed.rel_path, parsed.start_line, parsed.end_line) {
                Ok(res) => ToolOutput::ok_json(json!(res)),
                Err(e) => {
                    let hint = read_source_path_contract_hint(&parsed.rel_path);
                    ToolOutput::err(format!("read_source 读取失败: {e}{hint}"))
                }
            }
        })
    }
}

#[derive(Debug, Deserialize)]
struct VerifyQuoteArgs {
    rel_path: String,
    quote: String,
    #[serde(default)]
    expected_sha256: Option<String>,
}

pub struct VerifyQuoteTool;

impl Tool for VerifyQuoteTool {
    fn name(&self) -> &str {
        "verify_quote"
    }

    fn description(&self) -> &str {
        "确定性核验引文是否逐字出自指定源文件（仅做极薄换行/空白归一化，不做全半角/标点折算），返回 PASS/UNVERIFIED/FAIL 及原文上下文。"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "rel_path": { "type": "string", "description": "源文件相对路径" },
                "quote": { "type": "string", "description": "待核验的逐字引文" },
                "expected_sha256": { "type": "string", "description": "可选预期源文件 sha256" }
            },
            "required": ["rel_path", "quote"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(source_root) = ctx.source_root.as_ref() else {
                return ToolOutput::err("未配置只读源目录（--source-dir、/source add <目录> 或插件 sources/），无法核验引文；若刚新建或导入专科插件，请先运行 `/clear` 刷新只读真源前缀");
            };
            let parsed: VerifyQuoteArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("verify_quote 参数格式错误: {e}")),
            };

            let verification = verify_quote(
                source_root,
                &parsed.rel_path,
                &parsed.quote,
                parsed.expected_sha256.as_deref(),
            );

            ToolOutput::ok_json(json!(verification))
        })
    }
}
