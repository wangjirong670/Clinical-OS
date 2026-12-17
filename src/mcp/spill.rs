use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::attachments::{is_valid_image_header, MAX_ATTACHMENT_BYTES};
use crate::source::{compute_sha256_hex, display_clean_path};
use crate::tools::ToolOutput;

/// Inline text threshold: merged MCP text above 16 KiB is spilled to disk.
pub const MCP_INLINE_MAX_BYTES: usize = 16 * 1024;
/// Preview bytes returned inline for spilled text (UTF-8 boundary safe).
pub const MCP_PREVIEW_MAX_BYTES: usize = 4 * 1024;
/// Out-of-repo spill directory name under `<data_dir>`.
pub const MCP_OUTPUTS_DIR: &str = "mcp_outputs";

pub fn mcp_outputs_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(MCP_OUTPUTS_DIR)
}

/// Formats an MCP `tools/call` result into a bounded `ToolOutput`:
/// - merged text > 16 KiB -> full text atomically spilled to `<data_dir>/mcp_outputs/<sha256>.txt`
///   with only a bounded preview + path + sha256 returned to the model / JSONL;
/// - image blocks -> base64 decoded, magic-checked, spilled to `<sha256>.<ext>` (never inlined).
pub fn format_tool_result(
    result: &Value,
    server: &str,
    tool: &str,
    data_dir: Option<&Path>,
) -> ToolOutput {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut text_parts: Vec<String> = Vec::new();
    let mut image_entries: Vec<Value> = Vec::new();
    let mut unsupported_blocks: Vec<Value> = Vec::new();

    if let Some(blocks) = result.get("content").and_then(Value::as_array) {
        for block in blocks {
            let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
            match block_type {
                "text" => {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        text_parts.push(text.to_string());
                    }
                }
                "image" => {
                    image_entries.push(handle_image_block(block, data_dir));
                }
                "resource" => {
                    if let Some(text) = block
                        .get("resource")
                        .and_then(|r| r.get("text"))
                        .and_then(Value::as_str)
                    {
                        text_parts.push(text.to_string());
                    } else {
                        unsupported_blocks
                            .push(json!({ "type": "resource", "note": "非文本资源块未内联" }));
                    }
                }
                other => {
                    unsupported_blocks.push(json!({
                        "type": if other.is_empty() { "unknown" } else { other },
                        "note": "不支持的 MCP 内容块类型，未内联",
                    }));
                }
            }
        }
    }

    let merged_text = text_parts.join("\n\n");
    let total_bytes = merged_text.len();
    let total_lines = merged_text.lines().count();

    let mut payload = if total_bytes > MCP_INLINE_MAX_BYTES {
        match data_dir {
            Some(dir) => match spill_text(dir, &merged_text) {
                Ok(spilled) => json!({
                    "ok": !is_error,
                    "server": server,
                    "tool": tool,
                    "spilled": true,
                    "path": spilled.path,
                    "sha256": spilled.sha256,
                    "total_bytes": total_bytes,
                    "total_lines": total_lines,
                    "preview": spilled.preview,
                    "truncated": false,
                    "hint": format!(
                        "MCP 输出超过 {} KiB，完整原文已落盘至病例仓外独立文件（不进入病例仓与 sources/ 验真域）；可用 read_attachment(path=..., start_line=..., end_line=...) 分页回读。",
                        MCP_INLINE_MAX_BYTES / 1024
                    ),
                }),
                Err(err) => json!({
                    "ok": false,
                    "server": server,
                    "tool": tool,
                    "spilled": false,
                    "truncated": false,
                    "total_bytes": total_bytes,
                    "error": format!("MCP 超大输出落盘失败: {err}"),
                }),
            },
            None => {
                let preview = truncate_utf8(&merged_text, MCP_PREVIEW_MAX_BYTES).to_string();
                json!({
                    "ok": !is_error,
                    "server": server,
                    "tool": tool,
                    "spilled": false,
                    "truncated": true,
                    "total_bytes": total_bytes,
                    "total_lines": total_lines,
                    "content": preview,
                    "hint": "未配置 data_dir 数据目录，无法落盘完整输出；已显式截断为有界预览并标明 truncated=true 与 total_bytes。",
                })
            }
        }
    } else {
        json!({
            "ok": !is_error,
            "server": server,
            "tool": tool,
            "spilled": false,
            "content": merged_text,
            "total_bytes": total_bytes,
            "total_lines": total_lines,
        })
    };

    if !image_entries.is_empty() {
        payload["images"] = Value::Array(image_entries);
    }
    if !unsupported_blocks.is_empty() {
        payload["unsupported_blocks"] = Value::Array(unsupported_blocks);
    }
    if is_error {
        payload["error"] = json!("MCP 工具返回 isError=true");
    }

    ToolOutput {
        content: payload.to_string(),
        is_error,
        attachments: Vec::new(),
    }
}

struct SpilledText {
    path: String,
    sha256: String,
    preview: String,
}

fn spill_text(data_dir: &Path, text: &str) -> Result<SpilledText, String> {
    let bytes = text.as_bytes();
    let sha256 = compute_sha256_hex(bytes);
    let dir = mcp_outputs_dir(data_dir);
    fs::create_dir_all(&dir)
        .map_err(|err| format!("创建 mcp_outputs 目录 '{}' 失败: {err}", dir.display()))?;
    let filename = format!("{sha256}.txt");
    let dest = write_dedup_atomic(&dir, &filename, bytes)?;
    let clean_path = display_clean_path(&dunce::canonicalize(&dest).unwrap_or_else(|_| dest.clone()));
    Ok(SpilledText {
        path: clean_path,
        sha256,
        preview: truncate_utf8(text, MCP_PREVIEW_MAX_BYTES).to_string(),
    })
}

fn write_dedup_atomic(dir: &Path, filename: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    let dest = dir.join(filename);
    if dest.is_file() {
        return Ok(dest);
    }
    let tmp = dir.join(format!(
        ".{filename}.tmp-{}",
        &uuid::Uuid::new_v4().to_string()[..8]
    ));
    fs::write(&tmp, bytes)
        .map_err(|err| format!("写入临时落盘文件 '{}' 失败: {err}", tmp.display()))?;
    match fs::rename(&tmp, &dest) {
        Ok(()) => Ok(dest),
        Err(_) if dest.is_file() => {
            let _ = fs::remove_file(&tmp);
            Ok(dest)
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            Err(format!("落盘重命名到 '{}' 失败: {err}", dest.display()))
        }
    }
}

fn handle_image_block(block: &Value, data_dir: Option<&Path>) -> Value {
    let Some(data) = block.get("data").and_then(Value::as_str) else {
        return json!({ "kind": "image", "error": "MCP 图片块缺少 data 字段" });
    };
    let mime = block
        .get("mimeType")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    let bytes = match decode_base64(data) {
        Ok(b) => b,
        Err(err) => {
            return json!({ "kind": "image", "error": format!("base64 解码失败: {err}") });
        }
    };
    if bytes.is_empty() {
        return json!({ "kind": "image", "error": "图片内容为空" });
    }
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return json!({
            "kind": "image",
            "error": format!("图片大小 {} 字节超过上限 {} 字节", bytes.len(), MAX_ATTACHMENT_BYTES),
        });
    }
    let ext = match mime.as_deref() {
        Some(m) => match canon_image_ext_from_mime(m) {
            Some(ext) => {
                if !is_valid_image_header(ext, &bytes) {
                    return match sniff_image_ext(&bytes) {
                        Some(detected) if detected != ext => json!({
                            "kind": "image",
                            "error": format!("图片 MIME ({m}) 与文件魔数 ({detected}) 不符"),
                        }),
                        _ => json!({ "kind": "image", "error": "图片魔数校验失败" }),
                    };
                }
                ext
            }
            None => {
                return json!({ "kind": "image", "error": format!("不支持的图片 MIME 类型: {m}") });
            }
        },
        None => match sniff_image_ext(&bytes) {
            Some(ext) => ext,
            None => return json!({ "kind": "image", "error": "无法识别的图片魔数" }),
        },
    };
    let Some(dir) = data_dir else {
        return json!({
            "kind": "image",
            "mime_type": mime,
            "bytes": bytes.len(),
            "error": "未配置 data_dir 数据目录，无法落盘图片（未内联 base64）",
        });
    };
    let sha256 = compute_sha256_hex(&bytes);
    let out_dir = mcp_outputs_dir(dir);
    if let Err(err) = fs::create_dir_all(&out_dir) {
        return json!({ "kind": "image", "error": format!("创建 mcp_outputs 目录失败: {err}") });
    }
    let filename = format!("{sha256}.{ext}");
    match write_dedup_atomic(&out_dir, &filename, &bytes) {
        Ok(dest) => {
            let clean_path =
                display_clean_path(&dunce::canonicalize(&dest).unwrap_or_else(|_| dest.clone()));
            json!({
                "kind": "image",
                "spilled": true,
                "path": clean_path,
                "sha256": sha256,
                "bytes": bytes.len(),
                "mime_type": mime.unwrap_or_else(|| format!("image/{ext}")),
                "note": "图片已落盘至病例仓外；可用 view_image(path=...) 查看（仅作观察参考，非验真绿灯依据）。",
            })
        }
        Err(err) => json!({ "kind": "image", "error": err }),
    }
}

fn canon_image_ext_from_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        _ => None,
    }
}

fn sniff_image_ext(bytes: &[u8]) -> Option<&'static str> {
    ["png", "jpg", "gif", "webp"]
        .into_iter()
        .find(|ext| is_valid_image_header(ext, bytes))
}

pub fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }
    if cleaned.len() % 4 != 0 {
        return Err("base64 长度不是 4 的倍数".to_string());
    }
    let val = |c: u8| -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(cleaned.len() / 4 * 3);
    let total_chunks = cleaned.len() / 4;
    for (idx, chunk) in cleaned.chunks(4).enumerate() {
        let is_last = idx + 1 == total_chunks;
        let pad = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        if pad > 2 || (pad > 0 && !is_last) {
            return Err("非法 base64 填充".to_string());
        }
        let c0 = val(chunk[0]).ok_or_else(|| "非法 base64 字符".to_string())? as u32;
        let c1 = val(chunk[1]).ok_or_else(|| "非法 base64 字符".to_string())? as u32;
        out.push(((c0 << 2) | (c1 >> 4)) as u8);
        if pad < 2 {
            let c2 = val(chunk[2]).ok_or_else(|| "非法 base64 字符".to_string())? as u32;
            out.push((((c1 & 0x0F) << 4) | (c2 >> 2)) as u8);
            if pad < 1 {
                let c3 = val(chunk[3]).ok_or_else(|| "非法 base64 字符".to_string())? as u32;
                out.push((((c2 & 0x03) << 6) | c3) as u8);
            }
        }
    }
    Ok(out)
}

pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip_and_rejects_bad_input() {
        let raw = b"hello clinical-os";
        let enc = crate::attachments::encode_base64(raw);
        assert_eq!(decode_base64(&enc).unwrap(), raw);
        assert!(decode_base64("abc").is_err());
        assert!(decode_base64("a===").is_err());
    }

    #[test]
    fn small_text_is_inline_and_large_text_spills() {
        let small = json!({ "content": [{ "type": "text", "text": "hi" }] });
        let out = format_tool_result(&small, "srv", "tool", None);
        let v: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(v["spilled"], false);
        assert_eq!(v["content"], "hi");

        let tmp = std::env::temp_dir().join(format!("cos-mcp-spill-{}", uuid::Uuid::new_v4()));
        let big = "a".repeat(MCP_INLINE_MAX_BYTES + 100);
        let res = json!({ "content": [{ "type": "text", "text": big }] });
        let out2 = format_tool_result(&res, "srv", "tool", Some(&tmp));
        let v2: Value = serde_json::from_str(&out2.content).unwrap();
        assert_eq!(v2["spilled"], true);
        let path = v2["path"].as_str().unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap().len(), big.len());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
