---
name: plugin-author
description: 按开放插件标准格式（.claude-plugin/plugin.json）制作或增量更新专科插件（list_plugins / write_file / import_source；严禁手改 sources/ 真源原文）
---

# Clinical-OS 专科插件制作与更新标准指南（builtin:plugin-author）

本技能用于将专科工作法与只读真源打包为符合开放插件目录规范（`.claude-plugin/plugin.json`）的专科插件，确保 Clinical-OS 内核专科无关。

## 1. 标准插件目录结构

```text
<plugins_dir>/<plugin_id>/
├── .claude-plugin/
│   └── plugin.json          # 最小字段：{"name": "...", "version"?: "...", "description"?: "...", "author"?: ...}
├── skills/
│   └── <skill_id>/
│       └── SKILL.md         # YAML frontmatter (name, description) + 专科工作法正文
├── sources/                 # 只读纯文本真源（.md / .txt，自动挂载为 plugin:<name>/<rel_path>）
└── .mcp.json                # 可选外部 MCP Server 配置（本机进程启动边界：仅允许人类手工配置，write_file 严禁写入）
```

- `plugin_id` 非空、不可为 `builtin`，且不含 `/`、`\`、`:`。
- 禁止发明 `sourceDirs` 等外部绝对路径字段；插件随带真源统一放在本插件 `sources/` 目录内。

## 2. 真源红线（绝对不可违反）

1. **`write_file` 禁止写入 `sources/`**：`sources/` 只能通过 `import_source` 从本机 `from_path` 由 Rust 逐字节原样复制并计算 `sha256`。
2. **`write_file` 禁止写入 `.mcp.json`**：`.mcp.json` 会启动本机外部 MCP 进程，仅允许人类手工配置；插件制作只需产出清单、技能与真源，并在说明中提示用户手工配置 `.mcp.json`。
3. **`import_source` 仅接收 `.md` / `.txt` 纯文本**：若材料是 PDF/图片/Office 文档，请提示用户先用确定性工具导出为 `.md`/`.txt` 后再导入。
## 3. 三个极薄原语工作流

1. **查看现状**：`plugin_author(action="list_plugins")`。
2. **自由写清单与技能**：`plugin_author(action="write_file", plugin_id=..., rel_path=..., content=...)`
   - 写入 `.claude-plugin/plugin.json`；
   - 写入 `skills/<skill_id>/SKILL.md`（frontmatter 含 `name`、`description` 单行摘要；正文只写临床思维脉络、时间窗/算式提醒与 `sources/` 书目导航，勿搬运教材大段正文）。
3. **原样导入真源**：`plugin_author(action="import_source", plugin_id=..., from_path=..., target_subdir?)`，核对 `imported_count` 与 `sha256`。

## 4. 完成后提醒

由于 Prompt Cache 静态前缀不可在中途热重载，完成后请提示用户运行 `/clear` 或新开会话，以加载新插件及 `plugin:<name>/...` 真源索引。
