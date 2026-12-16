use std::fs;
use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{Tool, ToolAccess, ToolContext, ToolOutput};
use crate::attachments::{
    canon_image_ext, decode_clean_text_bytes, file_extension_lower, is_valid_image_header,
    mime_for_ext, scan_folder_files, AttachmentStore, MAX_ATTACHMENT_BYTES,
};
use crate::protocol::{AttachmentKind, AttachmentRef};
use crate::source::{compute_sha256_hex, display_clean_path};

const READ_ATTACHMENT_MAX_LINES: usize = 200;
const READ_ATTACHMENT_MAX_BYTES: usize = 24 * 1024;
const FOLDER_LIST_MAX_ENTRIES: usize = 200;

#[derive(Debug, Deserialize)]
struct ReadAttachmentArgs {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    attachment_id: Option<String>,
    #[serde(default)]
    rel_path: Option<String>,
    #[serde(default)]
    start_line: Option<usize>,
    #[serde(default)]
    end_line: Option<usize>,
}

pub struct ReadAttachmentTool;

impl Tool for ReadAttachmentTool {
    fn name(&self) -> &'static str {
        "read_attachment"
    }

    fn description(&self) -> &'static str {
        "只读查看本机绝对路径文件/目录或用户上传的对话附件：传 path（优先，本机绝对文件或目录路径）或 attachment_id（+ 可选 rel_path）。目录返回简洁相对路径文件清单；文本按行/字节防爆窗分页解码；图片/二进制返回元信息与路径。"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "优先使用：本机绝对文件或目录路径"
                },
                "attachment_id": {
                    "type": "string",
                    "description": "已上传附件 ID（单文件 <sha256>.<ext> 或文件夹 dir-<uuid>）"
                },
                "rel_path": {
                    "type": "string",
                    "description": "可选：文件夹附件内的相对路径"
                },
                "start_line": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "可选：读取文本文件时的起始行号（1-based，默认 1）"
                },
                "end_line": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "可选：读取文本文件时的结束行号（1-based，含）"
                }
            },
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let parsed: ReadAttachmentArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("read_attachment 参数格式错误: {e}")),
            };
            let path_opt = parsed.path.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let att_opt = parsed
                .attachment_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let rel_opt = parsed
                .rel_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());

            let resolved: PathBuf = if let Some(raw_path) = path_opt {
                let p = Path::new(raw_path);
                if !p.is_absolute() {
                    return ToolOutput::err(format!("path 必须是本机绝对路径: {raw_path}"));
                }
                if !p.exists() {
                    return ToolOutput::err(format!("路径不存在: {raw_path}"));
                }
                p.to_path_buf()
            } else if let Some(att_id) = att_opt {
                let Some(transcript) = ctx.transcript.as_ref() else {
                    return ToolOutput::err("未配置 --data-dir 数据目录，无法按 attachment_id 读取附件");
                };
                let store = AttachmentStore::new(transcript.data_dir());
                match store.resolve_entry_path(att_id, rel_opt) {
                    Ok(p) => p,
                    Err(e) => return ToolOutput::err(format!("read_attachment 定位失败: {e}")),
                }
            } else {
                return ToolOutput::err("read_attachment 需要提供 path 或 attachment_id");
            };

            if resolved.is_dir() {
                let scanned = match scan_folder_files(&resolved) {
                    Ok(s) => s,
                    Err(e) => return ToolOutput::err(format!("列举目录失败: {e}")),
                };
                let total_files = scanned.len();
                let truncated = total_files > FOLDER_LIST_MAX_ENTRIES;
                let entries: Vec<Value> = scanned
                    .iter()
                    .take(FOLDER_LIST_MAX_ENTRIES)
                    .map(|e| {
                        json!({
                            "rel_path": e.rel_path,
                            "kind": if e.is_image { "image" } else { "file" },
                            "bytes": e.bytes,
                        })
                    })
                    .collect();
                let disk_path = display_clean_path(&dunce::canonicalize(&resolved).unwrap_or(resolved));
                return ToolOutput::ok_json(json!({
                    "ok": true,
                    "kind": "folder",
                    "attachment_id": att_opt,
                    "disk_path": disk_path,
                    "total_files": total_files,
                    "truncated": truncated,
                    "entries": entries,
                }));
            }

            read_resolved_file(
                att_opt,
                rel_opt,
                &resolved,
                parsed.start_line,
                parsed.end_line,
            )
        })
    }
}

fn read_resolved_file(
    att_id: Option<&str>,
    rel_path: Option<&str>,
    path: &Path,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> ToolOutput {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) => return ToolOutput::err(format!("读取文件元数据失败: {e}")),
    };
    if meta.len() as usize > MAX_ATTACHMENT_BYTES {
        return ToolOutput::err(format!(
            "文件过大（{} 字节），超过上限 {} 字节",
            meta.len(),
            MAX_ATTACHMENT_BYTES
        ));
    }
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) => return ToolOutput::err(format!("读取文件内容失败: {e}")),
    };

    let disk_path = display_clean_path(&dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
    let sha256 = compute_sha256_hex(&bytes);
    let ext = file_extension_lower(&disk_path);

    if let Some(ce) = canon_image_ext(&ext) {
        return ToolOutput::ok_json(json!({
            "ok": true,
            "kind": "image",
            "attachment_id": att_id,
            "rel_path": rel_path,
            "disk_path": disk_path,
            "mime_type": mime_for_ext(ce),
            "bytes": bytes.len(),
            "sha256": sha256,
            "is_image": true,
            "note": "图片文件仅作视觉观察，非客观验真源；可调用 view_image 查看。",
        }));
    }

    let decoded = match decode_clean_text_bytes(&bytes) {
        Ok(d) => d,
        Err(_) => {
            return ToolOutput::ok_json(json!({
                "ok": true,
                "kind": "binary",
                "attachment_id": att_id,
                "rel_path": rel_path,
                "disk_path": disk_path,
                "mime_type": mime_for_ext(&ext),
                "bytes": bytes.len(),
                "sha256": sha256,
                "note": "二进制或非 UTF-8/GBK 纯文本格式，无法按行解码。",
            }));
        }
    };

    let normalized_eol = if decoded.text.contains('\r') {
        Some(decoded.text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        None
    };
    let text_ref = normalized_eol.as_deref().unwrap_or(&decoded.text);
    let all_lines = split_normalized_lines(text_ref);
    let total_lines = all_lines.len();

    let start = start_line.unwrap_or(1);
    if start == 0 {
        return ToolOutput::err("start_line 必须 >= 1");
    }
    if let Some(raw_end) = end_line {
        if raw_end < start {
            return ToolOutput::err(format!("end_line ({raw_end}) 不能小于 start_line ({start})"));
        }
    }

    if total_lines == 0 {
        return ToolOutput::ok_json(json!({
            "ok": true,
            "kind": "text",
            "attachment_id": att_id,
            "rel_path": rel_path,
            "disk_path": disk_path,
            "encoding": decoded.encoding,
            "sha256": sha256,
            "bytes": bytes.len(),
            "total_lines": 0,
            "start_line": start,
            "end_line": 0,
            "lines": [],
            "truncated": false,
        }));
    }

    let requested_end = end_line.unwrap_or(total_lines).min(total_lines);
    let mut lines = Vec::new();
    let mut accumulated_bytes = 0usize;
    if start <= total_lines {
        for ln in start..=requested_end {
            let line_text = all_lines[ln - 1];
            let line_bytes = line_text.len();
            if !lines.is_empty()
                && (lines.len() >= READ_ATTACHMENT_MAX_LINES
                    || accumulated_bytes.saturating_add(line_bytes) > READ_ATTACHMENT_MAX_BYTES)
            {
                break;
            }
            accumulated_bytes = accumulated_bytes.saturating_add(line_bytes);
            lines.push(json!({
                "line_number": ln,
                "text": line_text,
            }));
        }
    }

    let actual_end = lines
        .last()
        .and_then(|v| v["line_number"].as_u64())
        .map(|n| n as usize)
        .unwrap_or(requested_end);
    let truncated = start <= total_lines && actual_end < requested_end;

    let mut payload = json!({
        "ok": true,
        "kind": "text",
        "attachment_id": att_id,
        "rel_path": rel_path,
        "disk_path": disk_path,
        "encoding": decoded.encoding,
        "sha256": sha256,
        "bytes": bytes.len(),
        "total_lines": total_lines,
        "start_line": start,
        "end_line": actual_end,
        "lines": lines,
        "truncated": truncated,
    });
    if truncated {
        payload["next_start_line"] = json!(actual_end + 1);
    }
    ToolOutput::ok_json(payload)
}

fn split_normalized_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    trimmed.split('\n').collect()
}

#[derive(Debug, Deserialize)]
struct ViewImageArgs {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    attachment_id: Option<String>,
    #[serde(default)]
    rel_path: Option<String>,
}

pub struct ViewImageTool;

impl Tool for ViewImageTool {
    fn name(&self) -> &'static str {
        "view_image"
    }

    fn description(&self) -> &'static str {
        "按需加载本机绝对路径图片或上传图片附件/文件夹内图片（png/jpg/webp/gif）供视觉观察（非客观验真绿灯依据）。"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "优先使用：本机绝对图片路径"
                },
                "attachment_id": {
                    "type": "string",
                    "description": "单图片附件 ID（<sha256>.<ext>）或文件夹附件 ID（dir-<uuid>）"
                },
                "rel_path": {
                    "type": "string",
                    "description": "当 attachment_id 为文件夹时必填：图片在文件夹内的相对路径"
                }
            },
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let parsed: ViewImageArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("view_image 参数格式错误: {e}")),
            };
            let path_opt = parsed.path.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let att_opt = parsed
                .attachment_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let rel_opt = parsed
                .rel_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());

            // Zero-copy resolution: local absolute path > folder attachment > single attachment
            let (resolved_path, zero_copy_id, filename) = if let Some(raw_path) = path_opt {
                let p = Path::new(raw_path);
                if !p.is_absolute() {
                    return ToolOutput::err(format!("path 必须是本机绝对路径: {raw_path}"));
                }
                if !p.is_file() {
                    return ToolOutput::err(format!("图片路径不存在或不是常规文件: {raw_path}"));
                }
                let clean = display_clean_path(&dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
                let name = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&clean)
                    .to_string();
                (p.to_path_buf(), clean, name)
            } else if let Some(att_id) = att_opt {
                let Some(transcript) = ctx.transcript.as_ref() else {
                    return ToolOutput::err("未配置 --data-dir 数据目录，无法读取图片附件");
                };
                let store = AttachmentStore::new(transcript.data_dir());
                if AttachmentStore::validate_folder_id(att_id).is_ok() {
                    let Some(rel) = rel_opt else {
                        return ToolOutput::err("查看文件夹内图片时必须提供 rel_path");
                    };
                    let p = match store.resolve_entry_path(att_id, Some(rel)) {
                        Ok(p) => p,
                        Err(e) => return ToolOutput::err(format!("view_image 定位失败: {e}")),
                    };
                    if !p.is_file() {
                        return ToolOutput::err(format!("指定路径 '{rel}' 不是常规文件"));
                    }
                    let clean_rel = match crate::attachments::sanitize_rel_path(rel, false) {
                        Ok(r) => r,
                        Err(e) => return ToolOutput::err(format!("非法 rel_path: {e}")),
                    };
                    let name = p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&clean_rel)
                        .to_string();
                    (p, format!("{att_id}/{clean_rel}"), name)
                } else {
                    if rel_opt.is_some() {
                        return ToolOutput::err("单图片附件不支持 rel_path 参数");
                    }
                    let p = match store.resolve_entry_path(att_id, None) {
                        Ok(p) => p,
                        Err(e) => return ToolOutput::err(format!("view_image 定位失败: {e}")),
                    };
                    (p, att_id.to_string(), att_id.to_string())
                }
            } else {
                return ToolOutput::err("view_image 需要提供 path 或 attachment_id");
            };

            let ext = file_extension_lower(&resolved_path.to_string_lossy());
            let Some(ce) = canon_image_ext(&ext) else {
                return ToolOutput::err("仅支持 png/jpg/jpeg/webp/gif 图片格式");
            };
            let bytes = match fs::read(&resolved_path) {
                Ok(b) => b,
                Err(e) => return ToolOutput::err(format!("读取图片失败: {e}")),
            };
            if bytes.is_empty() || bytes.len() > MAX_ATTACHMENT_BYTES {
                return ToolOutput::err(format!("图片大小越界: {} 字节", bytes.len()));
            }
            let disk_path = display_clean_path(
                &dunce::canonicalize(&resolved_path).unwrap_or_else(|_| resolved_path.clone()),
            );

            // Minimal header sanity check: degrade corrupt files to readable text instead of sending invalid bytes upstream.
            if !is_valid_image_header(ce, &bytes) {
                return ToolOutput::ok_json(json!({
                    "ok": true,
                    "degraded": true,
                    "disk_path": disk_path,
                    "bytes": bytes.len(),
                    "note": "图片文件头损坏或非有效图像格式，已降级为文本提示（未发送图像载荷至上游模型）",
                }));
            }

            let sha256 = compute_sha256_hex(&bytes);
            let mime_type = mime_for_ext(ce).to_string();
            let img_att = AttachmentRef {
                id: zero_copy_id.clone(),
                filename,
                mime_type: mime_type.clone(),
                sha256: sha256.clone(),
                bytes: bytes.len() as u64,
                kind: AttachmentKind::Image,
                file_count: None,
            };

            ToolOutput::ok_with_attachments(
                json!({
                    "ok": true,
                    "image_id": zero_copy_id,
                    "disk_path": disk_path,
                    "mime_type": mime_type,
                    "bytes": bytes.len(),
                    "sha256": sha256,
                    "note": "已加载图片供视觉观察（非客观验真绿灯依据）",
                }),
                vec![img_att],
            )
        })
    }
}
