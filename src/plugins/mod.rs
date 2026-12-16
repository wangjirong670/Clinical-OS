use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

const SKILL_INDEX_DESC_MAX_CHARS: usize = 160;
const BUILTIN_PLUGIN_AUTHOR_MD: &str = include_str!("builtin_plugin_author.md");

/// Errors raised during plugin manifest / skill parsing or lookup.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PluginError {
    #[error("插件清单解析失败 ({path}): {reason}")]
    InvalidManifest { path: String, reason: String },

    #[error("技能 frontmatter 损坏 ({skill}): {reason}")]
    MalformedFrontmatter { skill: String, reason: String },

    #[error("读取技能 '{name}' 失败: {reason}")]
    Io { name: String, reason: String },
}

/// Errors raised when resolving a skill by name in `read_skill`.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SkillLookupError {
    #[error("技能名称不能为空。当前可用技能：{available}")]
    EmptyName { available: String },

    #[error("未找到技能 '{query}'。当前可用技能：{available}")]
    NotFound { query: String, available: String },

    #[error("技能短名 '{query}' 存在多个匹配（{candidates}），请改用完整 <plugin>:<skill> 名称。当前可用技能：{available}")]
    Ambiguous {
        query: String,
        candidates: String,
        available: String,
    },
}

/// Minimal Claude Code-compatible `.claude-plugin/plugin.json` manifest.
/// Unknown fields are silently ignored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<Value>,
}

/// Parsed YAML frontmatter fields from `SKILL.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillFrontmatter {
    pub name: String,
    pub description: String,
}

/// Metadata & lazy body reader for a discovered specialty or built-in skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
    pub qualified_name: String,
    pub plugin_name: String,
    pub skill_name: String,
    pub description: String,
    pub path: Option<PathBuf>,
    pub builtin_body: Option<&'static str>,
}

impl SkillEntry {
    /// Load full `SKILL.md` contents on demand (never injected into static prompt prefix).
    pub fn read_body(&self) -> Result<String, PluginError> {
        if let Some(body) = self.builtin_body {
            return Ok(body.to_string());
        }
        let Some(path) = self.path.as_ref() else {
            return Err(PluginError::Io {
                name: self.qualified_name.clone(),
                reason: "缺少技能文件路径与内置正文".to_string(),
            });
        };
        fs::read_to_string(path).map_err(|e| PluginError::Io {
            name: self.qualified_name.clone(),
            reason: e.to_string(),
        })
    }
}

/// Summary of a loaded specialty plugin directory.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedPlugin {
    pub manifest: PluginManifest,
    pub root_dir: PathBuf,
    pub skills: Vec<String>,
    pub has_sources: bool,
    pub has_mcp: bool,
}

/// Registry of discovered standard plugins, stably sorted `(plugin, skill)` entries,
/// and read-only `sources/` mount directories.
#[derive(Debug, Clone, Default)]
pub struct PluginRegistry {
    plugins: BTreeMap<String, LoadedPlugin>,
    skills: BTreeMap<(String, String), SkillEntry>,
    source_mounts: BTreeMap<String, PathBuf>,
}

impl PluginRegistry {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Scan `<plugins_dir>/*/.claude-plugin/plugin.json` (silently empty when absent)
    /// and optionally include built-in skills.
    pub fn load(plugins_dir: Option<&Path>, include_builtins: bool) -> Self {
        let mut reg = Self::default();

        if include_builtins {
            reg.register_builtin_skill("plugin-author", BUILTIN_PLUGIN_AUTHOR_MD);
        }

        let Some(root) = plugins_dir else {
            return reg;
        };
        if !root.is_dir() {
            return reg;
        }

        let entries = match fs::read_dir(root) {
            Ok(rd) => rd,
            Err(err) => {
                tracing::warn!(dir = %root.display(), error = %err, "读取插件根目录失败，视为空列表");
                return reg;
            }
        };

        let mut candidate_dirs = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                candidate_dirs.push(path);
            }
        }
        candidate_dirs.sort();

        for plugin_dir in candidate_dirs {
            reg.try_load_plugin_dir(&plugin_dir);
        }

        reg
    }

    fn try_load_plugin_dir(&mut self, plugin_dir: &Path) {
        let manifest_path = plugin_dir.join(".claude-plugin").join("plugin.json");
        if !manifest_path.is_file() {
            return;
        }

        let raw_manifest = match fs::read_to_string(&manifest_path) {
            Ok(s) => s,
            Err(err) => {
                tracing::warn!(
                    path = %manifest_path.display(),
                    error = %err,
                    "读取 plugin.json 失败，跳过该插件"
                );
                return;
            }
        };

        let mut manifest: PluginManifest = match serde_json::from_str(&raw_manifest) {
            Ok(m) => m,
            Err(err) => {
                tracing::warn!(
                    path = %manifest_path.display(),
                    error = %err,
                    "解析 plugin.json 失败，跳过该插件"
                );
                return;
            }
        };

        manifest.name = manifest.name.trim().to_string();
        if !is_valid_slug(&manifest.name) {
            tracing::warn!(
                path = %manifest_path.display(),
                name = %manifest.name,
                "plugin.json 中 name 为空、为保留名 builtin 或包含非法字符（/、\\、:），跳过该插件"
            );
            return;
        }

        if self.plugins.contains_key(&manifest.name) {
            tracing::warn!(
                plugin = %manifest.name,
                path = %plugin_dir.display(),
                "检测到重复插件名，跳过后者"
            );
            return;
        }

        let mut skill_names = Vec::new();
        let skills_dir = plugin_dir.join("skills");
        if skills_dir.is_dir() {
            if let Ok(rd) = fs::read_dir(&skills_dir) {
                let mut skill_dirs = Vec::new();
                for entry in rd.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        skill_dirs.push(path);
                    }
                }
                skill_dirs.sort();

                for skill_dir in skill_dirs {
                    let skill_md = skill_dir.join("SKILL.md");
                    if !skill_md.is_file() {
                        continue;
                    }
                    let Some(dir_name) = skill_dir.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    let raw_skill = match fs::read_to_string(&skill_md) {
                        Ok(s) => s,
                        Err(err) => {
                            tracing::warn!(
                                path = %skill_md.display(),
                                error = %err,
                                "读取 SKILL.md 失败，跳过该技能"
                            );
                            continue;
                        }
                    };
                    let fm = match parse_skill_frontmatter(&raw_skill, dir_name) {
                        Ok(fm) => fm,
                        Err(err) => {
                            tracing::warn!(
                                path = %skill_md.display(),
                                error = %err,
                                "SKILL.md frontmatter 损坏，跳过该技能"
                            );
                            continue;
                        }
                    };
                    let qualified_name = format!("{}:{}", manifest.name, fm.name);
                    let key = (manifest.name.clone(), fm.name.clone());
                    if self.skills.contains_key(&key) {
                        tracing::warn!(
                            skill = %qualified_name,
                            path = %skill_md.display(),
                            "插件内技能重名，跳过后者"
                        );
                        continue;
                    }
                    skill_names.push(qualified_name.clone());
                    self.skills.insert(
                        key,
                        SkillEntry {
                            qualified_name,
                            plugin_name: manifest.name.clone(),
                            skill_name: fm.name,
                            description: fm.description,
                            path: Some(skill_md),
                            builtin_body: None,
                        },
                    );
                }
            }
        }
        skill_names.sort();

        let sources_dir = plugin_dir.join("sources");
        let has_sources = sources_dir.is_dir();
        if has_sources {
            self.source_mounts.insert(manifest.name.clone(), sources_dir);
        }

        let has_mcp = plugin_dir.join(".mcp.json").is_file();

        self.plugins.insert(
            manifest.name.clone(),
            LoadedPlugin {
                manifest,
                root_dir: plugin_dir.to_path_buf(),
                skills: skill_names,
                has_sources,
                has_mcp,
            },
        );
    }

    fn register_builtin_skill(&mut self, fallback_name: &str, raw: &'static str) {
        let fm = parse_skill_frontmatter(raw, fallback_name).unwrap_or_else(|err| {
            tracing::warn!(
                skill = %fallback_name,
                error = %err,
                "内置技能 frontmatter 解析失败，使用回退名"
            );
            SkillFrontmatter {
                name: fallback_name.to_string(),
                description: String::new(),
            }
        });
        let qualified_name = format!("builtin:{}", fm.name);
        let key = ("builtin".to_string(), fm.name.clone());
        self.skills.insert(
            key,
            SkillEntry {
                qualified_name,
                plugin_name: "builtin".to_string(),
                skill_name: fm.name,
                description: fm.description,
                path: None,
                builtin_body: Some(raw),
            },
        );
    }

    pub fn has_skills(&self) -> bool {
        !self.skills.is_empty()
    }

    pub fn plugins(&self) -> &BTreeMap<String, LoadedPlugin> {
        &self.plugins
    }

    pub fn skills(&self) -> impl Iterator<Item = &SkillEntry> {
        self.skills.values()
    }

    pub fn source_mounts(&self) -> &BTreeMap<String, PathBuf> {
        &self.source_mounts
    }

    pub fn available_qualified_names(&self) -> Vec<String> {
        self.skills.values().map(|s| s.qualified_name.clone()).collect()
    }

    /// Resolve a skill by `<plugin>:<skill>` qualified name or globally unique short `<skill>` name.
    pub fn resolve_skill(&self, name: &str) -> Result<&SkillEntry, SkillLookupError> {
        let query = name.trim();
        let available = self.available_qualified_names_display();
        if query.is_empty() {
            return Err(SkillLookupError::EmptyName { available });
        }

        if let Some((plugin, skill)) = query.split_once(':') {
            let key = (plugin.trim().to_string(), skill.trim().to_string());
            return self
                .skills
                .get(&key)
                .ok_or_else(|| SkillLookupError::NotFound {
                    query: query.to_string(),
                    available,
                });
        }

        let matches: Vec<&SkillEntry> = self
            .skills
            .values()
            .filter(|entry| entry.skill_name == query)
            .collect();
        match matches.len() {
            1 => Ok(matches[0]),
            0 => Err(SkillLookupError::NotFound {
                query: query.to_string(),
                available,
            }),
            _ => {
                let candidates = matches
                    .iter()
                    .map(|e| e.qualified_name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(SkillLookupError::Ambiguous {
                    query: query.to_string(),
                    candidates,
                    available,
                })
            }
        }
    }

    fn available_qualified_names_display(&self) -> String {
        let names = self.available_qualified_names();
        if names.is_empty() {
            "(无)".to_string()
        } else {
            names.join(", ")
        }
    }

    /// Format a compact, stably sorted `(plugin, skill)` index block for the static system prefix.
    /// Never includes full `SKILL.md` bodies.
    pub fn format_skills_index_prompt(&self) -> Option<String> {
        if self.skills.is_empty() {
            return None;
        }
        let mut lines = Vec::with_capacity(self.skills.len() + 2);
        lines.push("## 已加载专科技能索引（渐进式披露）".to_string());
        lines.push("需要遵循某项技能工作法时，请调用 `read_skill` 读取完整指引：".to_string());
        for entry in self.skills.values() {
            let summary = truncate_single_line(&entry.description, SKILL_INDEX_DESC_MAX_CHARS);
            if summary.is_empty() {
                lines.push(format!("- `{}`", entry.qualified_name));
            } else {
                lines.push(format!("- `{}`: {}", entry.qualified_name, summary));
            }
        }
        Some(lines.join("\n"))
    }
}

/// Deterministic, dependency-free parser for `SKILL.md` YAML frontmatter.
///
/// Rules:
/// - If file does not start with `---`, warn and fall back to `name = fallback_dir_name`, `description = ""`.
/// - If file starts with `---`, scan until closing `---`; unclosed block or top-level non-comment line
///   without `:` returns `Err(PluginError::MalformedFrontmatter)`.
/// - Missing `name` falls back to `fallback_dir_name`; missing `description` warns and defaults to `""`.
pub fn parse_skill_frontmatter(
    raw: &str,
    fallback_dir_name: &str,
) -> Result<SkillFrontmatter, PluginError> {
    let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut lines = stripped.lines();
    let Some(first_line) = lines.next() else {
        tracing::warn!(skill = %fallback_dir_name, "SKILL.md 为空，回退目录名");
        return Ok(SkillFrontmatter {
            name: fallback_dir_name.to_string(),
            description: String::new(),
        });
    };

    if first_line.trim() != "---" {
        tracing::warn!(skill = %fallback_dir_name, "SKILL.md 缺少 YAML frontmatter，回退目录名");
        return Ok(SkillFrontmatter {
            name: fallback_dir_name.to_string(),
            description: String::new(),
        });
    }

    let mut closed = false;
    let mut parsed_name: Option<String> = None;
    let mut parsed_description: Option<String> = None;
    let mut in_description_block = false;

    for line in lines {
        if line.trim() == "---" {
            closed = true;
            break;
        }
        let trimmed_end = line.trim_end();
        if trimmed_end.trim().is_empty() || trimmed_end.trim_start().starts_with('#') {
            continue;
        }

        // Indented continuation or nested YAML lines (e.g. multi-line description or list items).
        if line.starts_with(' ') || line.starts_with('\t') {
            if in_description_block {
                let piece = line.trim();
                if !piece.is_empty() {
                    let buf = parsed_description.get_or_insert_with(String::new);
                    if !buf.is_empty() {
                        buf.push(' ');
                    }
                    buf.push_str(piece);
                }
            }
            continue;
        }

        in_description_block = false;

        let Some((raw_key, raw_val)) = trimmed_end.split_once(':') else {
            return Err(PluginError::MalformedFrontmatter {
                skill: fallback_dir_name.to_string(),
                reason: format!("frontmatter 存在缺少 ':' 的顶层非法行: '{}'", trimmed_end.trim()),
            });
        };

        let key = raw_key.trim();
        if key.is_empty() {
            return Err(PluginError::MalformedFrontmatter {
                skill: fallback_dir_name.to_string(),
                reason: "frontmatter 键名不能为空".to_string(),
            });
        }

        let val_trimmed = raw_val.trim();
        match key {
            "name" => {
                let clean = strip_matching_quotes(val_trimmed);
                if !clean.is_empty() {
                    parsed_name = Some(clean.to_string());
                }
            }
            "description" => {
                if val_trimmed == "|" || val_trimmed == ">" || val_trimmed == "|-" || val_trimmed == ">-"
                {
                    in_description_block = true;
                    parsed_description = Some(String::new());
                } else if val_trimmed.is_empty() {
                    in_description_block = true;
                    parsed_description = Some(String::new());
                } else {
                    parsed_description = Some(strip_matching_quotes(val_trimmed).to_string());
                }
            }
            _ => {}
        }
    }

    if !closed {
        return Err(PluginError::MalformedFrontmatter {
            skill: fallback_dir_name.to_string(),
            reason: "frontmatter 缺少闭合 '---' 行".to_string(),
        });
    }

    let name = parsed_name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_dir_name.to_string());

    let description = parsed_description
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    if description.is_empty() {
        tracing::warn!(skill = %name, "SKILL.md 缺少 description，将记为空摘要");
    }

    Ok(SkillFrontmatter { name, description })
}

/// Validate plugin / skill directory identifier (non-empty, not `builtin`, no path separators or `:`).
pub fn is_valid_slug(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && !id.eq_ignore_ascii_case("builtin")
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains(':')
        && !id.contains('\0')
}

fn strip_matching_quotes(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn truncate_single_line(raw: &str, max_chars: usize) -> String {
    let single: String = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut out = String::new();
    for (idx, ch) in single.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "clinical-os-plugins-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn frontmatter_parses_normal_fallback_and_malformed_cases() {
        let normal = "---\nname: \"tuina-eval\"\ndescription: '推拿科查体与手法规范'\nallowed-tools: Read\n---\n# 正文";
        let fm = parse_skill_frontmatter(normal, "dir-a").unwrap();
        assert_eq!(fm.name, "tuina-eval");
        assert_eq!(fm.description, "推拿科查体与手法规范");

        // Missing name -> directory fallback; missing description -> empty without rejecting.
        let no_name_no_desc = "---\nversion: 1.0\n---\n# 正文";
        let fm2 = parse_skill_frontmatter(no_name_no_desc, "fallback-skill").unwrap();
        assert_eq!(fm2.name, "fallback-skill");
        assert_eq!(fm2.description, "");

        // Missing frontmatter entirely -> fallback to directory name + empty description.
        let plain_md = "# 无 frontmatter 技能\n直接写正文";
        let fm3 = parse_skill_frontmatter(plain_md, "plain-skill").unwrap();
        assert_eq!(fm3.name, "plain-skill");
        assert_eq!(fm3.description, "");

        // Unclosed frontmatter -> error.
        let unclosed = "---\nname: broken\ndescription: oops\n# 正文";
        assert!(parse_skill_frontmatter(unclosed, "broken").is_err());

        // Top-level junk line without colon -> error.
        let junk = "---\nname: bad\nnot a valid key value line\n---\n正文";
        assert!(parse_skill_frontmatter(junk, "bad").is_err());
    }

    #[test]
    fn registry_silently_empty_when_dir_missing_and_sorts_stably() {
        let missing = std::env::temp_dir().join(format!("nonexistent-{}", uuid::Uuid::new_v4()));
        let empty_reg = PluginRegistry::load(Some(&missing), false);
        assert!(!empty_reg.has_skills());
        assert!(empty_reg.format_skills_index_prompt().is_none());

        let builtin_only = PluginRegistry::load(Some(&missing), true);
        assert!(builtin_only.has_skills());
        assert_eq!(
            builtin_only.available_qualified_names(),
            vec!["builtin:plugin-author"]
        );
        let builtin_entry = builtin_only.resolve_skill("builtin:plugin-author").unwrap();
        assert!(builtin_entry
            .read_body()
            .unwrap()
            .contains("import_source"));

        let root = temp_dir("sort");
        let p_b = root.join("dir-b");
        fs::create_dir_all(p_b.join(".claude-plugin")).unwrap();
        fs::create_dir_all(p_b.join("skills/s2")).unwrap();
        fs::write(
            p_b.join(".claude-plugin/plugin.json"),
            r#"{"name":"beta","author":"Dr. B"}"#,
        )
        .unwrap();
        fs::write(
            p_b.join("skills/s2/SKILL.md"),
            "---\nname: z-skill\ndescription: Beta Z\n---\nSECRET_BODY_B",
        )
        .unwrap();

        let p_a = root.join("dir-a");
        fs::create_dir_all(p_a.join(".claude-plugin")).unwrap();
        fs::create_dir_all(p_a.join("skills/s1")).unwrap();
        fs::write(
            p_a.join(".claude-plugin/plugin.json"),
            r#"{"name":"alpha","author":{"name":"Dr. A"},"unknown":123}"#,
        )
        .unwrap();
        fs::write(
            p_a.join("skills/s1/SKILL.md"),
            "---\nname: a-skill\ndescription: Alpha A\n---\nSECRET_BODY_A",
        )
        .unwrap();

        let reg = PluginRegistry::load(Some(&root), true);
        let names = reg.available_qualified_names();
        assert_eq!(
            names,
            vec!["alpha:a-skill", "beta:z-skill", "builtin:plugin-author"]
        );

        let idx = reg.format_skills_index_prompt().unwrap();
        assert!(idx.contains("alpha:a-skill"));
        assert!(idx.contains("beta:z-skill"));
        assert!(!idx.contains("SECRET_BODY_A"));
        assert!(!idx.contains("SECRET_BODY_B"));

        // Short name unique lookup works.
        let resolved = reg.resolve_skill("a-skill").unwrap();
        assert_eq!(resolved.qualified_name, "alpha:a-skill");
        assert!(resolved.read_body().unwrap().contains("SECRET_BODY_A"));

        let _ = fs::remove_dir_all(&root);
    }
}
