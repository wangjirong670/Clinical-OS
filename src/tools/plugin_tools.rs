use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{Tool, ToolAccess, ToolContext, ToolOutput};
use crate::plugins::{is_valid_slug, PluginRegistry};
use crate::source::{compute_sha256_hex, display_clean_path, SourceRoot};

const IMPORT_FILES_PREVIEW_LIMIT: usize = 50;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PluginAuthorAction {
    ListPlugins,
    WriteFile,
    ImportSource,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginAuthorArgs {
    action: PluginAuthorAction,
    #[serde(default)]
    plugin_id: Option<String>,
    #[serde(default)]
    rel_path: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    from_path: Option<String>,
    #[serde(default)]
    target_subdir: Option<String>,
}

#[derive(Debug, Serialize)]
struct ImportedFileEntry {
    rel_path: String,
    source_ref: String,
    sha256: String,
    bytes: usize,
}

/// Plugin authoring tool with 3 orthogonal actions (`list_plugins`, `write_file`, `import_source`).
/// `write_file` hard-blocks `sources/`; `sources/` can only be populated byte-for-byte via `import_source`.
pub struct PluginAuthorTool;

impl Tool for PluginAuthorTool {
    fn name(&self) -> &str {
        "plugin_author"
    }

    fn description(&self) -> &str {
        "按开放插件标准（.claude-plugin/plugin.json）制作或更新专科插件（list_plugins / write_file / import_source）。红线：write_file 严禁写入 sources/；sources/ 真源只能由 import_source 从本机 from_path 逐字节原样复制并计算 sha256。"
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::WriteBranch
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list_plugins", "write_file", "import_source"],
                    "description": "操作类型"
                },
                "plugin_id": {
                    "type": "string",
                    "description": "插件目录标识（非空、非 builtin，不含 /、\\、:）"
                },
                "rel_path": {
                    "type": "string",
                    "description": "write_file 必填：相对于插件根目录的文件路径（如 .claude-plugin/plugin.json 或 skills/<name>/SKILL.md；禁止写入 sources/）"
                },
                "content": {
                    "type": "string",
                    "description": "write_file 必填：要写入的完整文本内容"
                },
                "from_path": {
                    "type": "string",
                    "description": "import_source 必填：本机现有 .md/.txt 文件或目录路径（逐字节原样复制进 sources/）"
                },
                "target_subdir": {
                    "type": "string",
                    "description": "import_source 可选：目标子目录（相对于插件 sources/）"
                }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(plugins_dir) = ctx.plugins_dir.as_deref() else {
                return ToolOutput::err("当前未配置插件目录（--plugins-dir 或 --data-dir），无法执行 plugin_author");
            };
            let parsed: PluginAuthorArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("plugin_author 参数格式错误: {e}")),
            };
            match parsed.action {
                PluginAuthorAction::ListPlugins => handle_list_plugins(plugins_dir),
                PluginAuthorAction::WriteFile => handle_write_file(plugins_dir, parsed),
                PluginAuthorAction::ImportSource => handle_import_source(plugins_dir, parsed),
            }
        })
    }
}

fn require_plugin_id(raw: Option<&str>) -> Result<String, String> {
    let id = raw.map(str::trim).unwrap_or("");
    if !is_valid_slug(id) {
        return Err(format!(
            "非法 plugin_id '{id}'：不能为空、不可为 builtin，且不可包含 /、\\、:"
        ));
    }
    Ok(id.to_string())
}

fn handle_list_plugins(plugins_dir: &Path) -> ToolOutput {
    let reg = PluginRegistry::load(Some(plugins_dir), false);
    let mut items = Vec::with_capacity(reg.plugins().len());
    for plugin in reg.plugins().values() {
        let plugin_id = plugin
            .root_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&plugin.manifest.name)
            .to_string();
        let source_file_count = SourceRoot::new(plugin.root_dir.join("sources"))
            .and_then(|r| r.list_text_files())
            .map(|v| v.len())
            .unwrap_or(0);
        items.push(json!({
            "plugin_id": plugin_id,
            "name": plugin.manifest.name,
            "version": plugin.manifest.version,
            "description": plugin.manifest.description,
            "skills": plugin.skills,
            "has_sources": plugin.has_sources,
            "source_file_count": source_file_count,
            "has_mcp": plugin.has_mcp,
        }));
    }

    ToolOutput::ok_json(json!({
        "ok": true,
        "action": "list_plugins",
        "plugins_dir": display_clean_path(plugins_dir),
        "count": items.len(),
        "plugins": items,
    }))
}

fn handle_write_file(plugins_dir: &Path, parsed: PluginAuthorArgs) -> ToolOutput {
    let plugin_id = match require_plugin_id(parsed.plugin_id.as_deref()) {
        Ok(id) => id,
        Err(e) => return ToolOutput::err(e),
    };
    let raw_rel = parsed.rel_path.as_deref().map(str::trim).unwrap_or("");
    let clean_rel = match validate_write_rel_path(raw_rel) {
        Ok(r) => r,
        Err(e) => return ToolOutput::err(e),
    };
    let Some(content) = parsed.content else {
        return ToolOutput::err("write_file 需要提供 content");
    };

    let dest = plugins_dir.join(&plugin_id).join(&clean_rel);
    if let Some(parent) = dest.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            return ToolOutput::err(format!("创建目录失败: {e}"));
        }
    }
    if let Err(e) = fs::write(&dest, content.as_bytes()) {
        return ToolOutput::err(format!("写入插件文件失败: {e}"));
    }

    ToolOutput::ok_json(json!({
        "ok": true,
        "action": "write_file",
        "plugin_id": plugin_id,
        "rel_path": clean_rel,
        "path": display_clean_path(&dest),
        "bytes": content.len(),
    }))
}

fn validate_write_rel_path(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.starts_with('/') || raw.starts_with('\\') || raw.contains(':') || raw.contains('\0') {
        return Err(format!("非法 rel_path '{raw}'：必须为插件内相对路径"));
    }
    let normalized = raw.replace('\\', "/");
    let mut segs = Vec::new();
    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(format!("非法 rel_path '{raw}'：禁止空段或路径穿越"));
        }
        segs.push(seg);
    }
    if segs.is_empty() {
        return Err("rel_path 不能为空".to_string());
    }
    if segs[0].eq_ignore_ascii_case("sources") {
        return Err(
            "红线拦截：禁止通过 write_file 写入或修改 sources/ 目录；请调用 import_source 从本机路径原样复制真源"
                .to_string(),
        );
    }
    if segs.iter().any(|s| s.eq_ignore_ascii_case(".mcp.json")) {
        return Err(
            "红线拦截：禁止通过 write_file 写入 .mcp.json（涉及本机 MCP 进程启动，仅允许人类手工配置）"
                .to_string(),
        );
    }
    Ok(segs.join("/"))
}

fn handle_import_source(plugins_dir: &Path, parsed: PluginAuthorArgs) -> ToolOutput {
    if parsed.content.is_some() {
        return ToolOutput::err("import_source 严禁传入 content；只能由 from_path 逐字节原样复制");
    }
    let plugin_id = match require_plugin_id(parsed.plugin_id.as_deref()) {
        Ok(id) => id,
        Err(e) => return ToolOutput::err(e),
    };
    let from_raw = parsed.from_path.as_deref().map(str::trim).unwrap_or("");
    if from_raw.is_empty() {
        return ToolOutput::err("import_source 需要提供本地路径 from_path");
    }
    let target_subdir = match normalize_target_subdir(parsed.target_subdir.as_deref()) {
        Ok(rel) => rel,
        Err(e) => return ToolOutput::err(e),
    };
    let canon_src = match dunce::canonicalize(Path::new(from_raw)) {
        Ok(p) => p,
        Err(e) => return ToolOutput::err(format!("from_path 不存在或不可读 ({from_raw}): {e}")),
    };

    let plugin_root = plugins_dir.join(&plugin_id);
    let sources_root = plugin_root.join("sources");
    let dest_base = if target_subdir.as_os_str().is_empty() {
        sources_root.clone()
    } else {
        sources_root.join(&target_subdir)
    };
    let subdir_prefix = path_to_forward_slash(&target_subdir);
    let mount_name = read_manifest_name(&plugin_root).unwrap_or_else(|| plugin_id.clone());

    let mut imported_files: Vec<ImportedFileEntry> = Vec::new();
    let mut skipped_non_text: usize = 0;

    if canon_src.is_file() {
        let Some(file_name) = canon_src.file_name().and_then(|n| n.to_str()) else {
            return ToolOutput::err("from_path 文件名不是有效 UTF-8");
        };
        if file_name.starts_with('.') || !is_supported_text_extension(&canon_src) {
            return ToolOutput::err("import_source 仅支持 .md / .txt 纯文本真源");
        }
        let rel_path = join_forward_rel(&subdir_prefix, file_name);
        match copy_file_byte_exact(&canon_src, &dest_base.join(file_name)) {
            Ok((sha256, bytes)) => imported_files.push(ImportedFileEntry {
                source_ref: format!("plugin:{mount_name}/{rel_path}"),
                rel_path,
                sha256,
                bytes,
            }),
            Err(e) => return ToolOutput::err(e),
        }
    } else if canon_src.is_dir() {
        let mut visited_dirs = HashSet::from([PathBuf::from(display_clean_path(&canon_src))]);
        if let Err(e) = import_dir_recursive(
            &canon_src,
            &canon_src,
            &dest_base,
            &subdir_prefix,
            &mount_name,
            &mut visited_dirs,
            &mut imported_files,
            &mut skipped_non_text,
        ) {
            return ToolOutput::err(e);
        }
    } else {
        return ToolOutput::err(format!("from_path 既不是文件也不是目录: {}", display_clean_path(&canon_src)));
    }

    let total_files = imported_files.len();
    let files_truncated = total_files > IMPORT_FILES_PREVIEW_LIMIT;
    if files_truncated {
        imported_files.truncate(IMPORT_FILES_PREVIEW_LIMIT);
    }

    let mut payload = json!({
        "ok": true,
        "action": "import_source",
        "plugin_id": plugin_id,
        "sources_dir": display_clean_path(&sources_root),
        "imported_count": total_files,
        "skipped_non_text": skipped_non_text,
        "total_files": total_files,
        "files_truncated": files_truncated,
        "files": imported_files,
    });
    if files_truncated {
        payload["hint"] = json!(format!("共导入 {total_files} 个文件，仅预览前 {IMPORT_FILES_PREVIEW_LIMIT} 条。"));
    } else if total_files == 0 {
        payload["hint"] = json!("未在源目录中发现 .md / .txt 纯文本文件。");
    }
    ToolOutput::ok_json(payload)
}

fn read_manifest_name(plugin_root: &Path) -> Option<String> {
    let raw = fs::read_to_string(plugin_root.join(".claude-plugin").join("plugin.json")).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let trimmed = val.get("name")?.as_str()?.trim();
    if is_valid_slug(trimmed) {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn normalize_target_subdir(raw: Option<&str>) -> Result<PathBuf, String> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty() && *s != ".") else {
        return Ok(PathBuf::new());
    };
    if Path::new(s).is_absolute() || s.contains(':') || s.contains('\0') {
        return Err(format!("非法 target_subdir '{s}'：禁止绝对路径或盘符"));
    }
    let mut rel = PathBuf::new();
    for comp in Path::new(s).components() {
        match comp {
            Component::Normal(seg) => {
                if seg.to_string_lossy().starts_with('.') {
                    return Err(format!("非法 target_subdir '{s}'：禁止隐藏目录段"));
                }
                rel.push(seg);
            }
            Component::CurDir => {}
            _ => return Err(format!("非法 target_subdir '{s}'：禁止路径穿越")),
        }
    }
    Ok(rel)
}

fn is_supported_text_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("txt") || e.eq_ignore_ascii_case("md"))
}

fn path_to_forward_slash(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn join_forward_rel(prefix: &str, suffix: &str) -> String {
    if prefix.is_empty() {
        suffix.to_string()
    } else {
        format!("{prefix}/{suffix}")
    }
}

fn copy_file_byte_exact(src: &Path, dest: &Path) -> Result<(String, usize), String> {
    let bytes = fs::read(src)
        .map_err(|e| format!("读取源文件失败 ({}): {e}", display_clean_path(src)))?;
    let sha256 = compute_sha256_hex(&bytes);
    let byte_len = bytes.len();
    if dunce::canonicalize(dest).is_ok_and(|c| c == src) {
        return Ok((sha256, byte_len));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建目标目录失败 ({}): {e}", display_clean_path(parent)))?;
    }
    fs::write(dest, &bytes)
        .map_err(|e| format!("写入目标真源失败 ({}): {e}", display_clean_path(dest)))?;
    Ok((sha256, byte_len))
}

#[allow(clippy::too_many_arguments)]
fn import_dir_recursive(
    canon_root: &Path,
    dir: &Path,
    dest_base: &Path,
    subdir_prefix: &str,
    mount_name: &str,
    visited_dirs: &mut HashSet<PathBuf>,
    imported: &mut Vec<ImportedFileEntry>,
    skipped_non_text: &mut usize,
) -> Result<(), String> {
    let rd = fs::read_dir(dir)
        .map_err(|e| format!("读取源目录失败 ({}): {e}", display_clean_path(dir)))?;
    let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());

    let clean_root = PathBuf::from(display_clean_path(canon_root));
    for entry in entries {
        if entry.file_name().to_string_lossy().starts_with('.') {
            if entry.path().is_file() {
                *skipped_non_text += 1;
            }
            continue;
        }
        let Ok(canon) = dunce::canonicalize(entry.path()) else {
            continue;
        };
        let clean_canon = PathBuf::from(display_clean_path(&canon));
        let Ok(rel) = clean_canon.strip_prefix(&clean_root) else {
            continue;
        };
        let inner_rel = path_to_forward_slash(rel);
        if inner_rel.is_empty() {
            continue;
        }
        if canon.is_dir() {
            if visited_dirs.insert(clean_canon) {
                import_dir_recursive(
                    canon_root,
                    &canon,
                    dest_base,
                    subdir_prefix,
                    mount_name,
                    visited_dirs,
                    imported,
                    skipped_non_text,
                )?;
            }
        } else if canon.is_file() {
            if is_supported_text_extension(&canon) {
                let (sha256, bytes) = copy_file_byte_exact(&canon, &dest_base.join(&inner_rel))?;
                let rel_path = join_forward_rel(subdir_prefix, &inner_rel);
                imported.push(ImportedFileEntry {
                    source_ref: format!("plugin:{mount_name}/{rel_path}"),
                    rel_path,
                    sha256,
                    bytes,
                });
            } else {
                *skipped_non_text += 1;
            }
        }
    }
    Ok(())
}
