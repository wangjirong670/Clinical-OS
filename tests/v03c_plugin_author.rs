use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};

use clinical_os::api::build_thin_runtime_system_prompt_with_plugins;
use clinical_os::ledger::CheckStatus;
use clinical_os::plugins::PluginRegistry;
use clinical_os::source::{compute_sha256_hex, SourceRoot};
use clinical_os::tools::{ToolAccess, ToolContext, ToolRegistry};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[tokio::test]
async fn builtin_plugin_author_is_progressively_disclosed_and_readable() {
    let reg = Arc::new(PluginRegistry::load(None, true));
    assert!(reg.has_skills());
    assert_eq!(reg.available_qualified_names(), vec!["builtin:plugin-author"]);

    // Prefix index must contain ONLY summary, never full guide sections.
    let index = reg.format_skills_index_prompt().unwrap();
    assert!(index.contains("builtin:plugin-author"));
    assert!(!index.contains("三个极薄原语工作流"));

    // ReadSkillTool returns full authoring guide.
    let ctx = ToolContext {
        plugins: Arc::clone(&reg),
        ..ToolContext::default()
    };
    let tools = ToolRegistry::for_context(&ctx);
    assert!(!tools.contains("plugin_author"));
    let read_skill = tools.get("read_skill").expect("read_skill registered");
    let out = read_skill
        .execute(json!({ "name": "builtin:plugin-author" }), &ctx)
        .await;
    assert!(!out.is_error, "{}", out.content);
    let val: Value = serde_json::from_str(&out.content).unwrap();
    let body = val["body"].as_str().unwrap();
    assert!(body.contains("list_plugins"));
    assert!(body.contains("write_file"));
    assert!(body.contains("import_source"));
    assert!(body.contains("/clear"));
}

#[tokio::test]
async fn plugin_author_end_to_end_workflow_byte_exact_sources_and_reload_verify_pass() {
    let tmp = TempDir::new("v03c_plugin_author_e2e");
    let plugins_dir = tmp.path().join("plugins");
    let raw_corpus = tmp.path().join("raw_materials");
    fs::create_dir_all(raw_corpus.join("chapters/images")).unwrap();
    fs::create_dir_all(raw_corpus.join(".git")).unwrap();

    // Synthetic pure-text sources (including CRLF to verify exact byte preservation, zero normalization)
    let single_file = tmp.path().join("single_guideline.txt");
    let single_bytes = b"Synthetic Guideline Line 1\r\nSynthetic Quote: Alpha-Beta-99.\r\n";
    fs::write(&single_file, single_bytes).unwrap();
    let single_sha = compute_sha256_hex(single_bytes);

    let ch1_file = raw_corpus.join("chapters/ch01.md");
    let ch1_bytes = "# 第一章 合成测试总论\n特定体征出现时应先排除颈髓压迫。\n".as_bytes();
    fs::write(&ch1_file, ch1_bytes).unwrap();
    let ch1_sha = compute_sha256_hex(ch1_bytes);

    // Non-text & hidden files that MUST be skipped cleanly
    fs::write(raw_corpus.join("chapters/images/fig1.jpg"), b"\xff\xd8\xff\xe0").unwrap();
    fs::write(raw_corpus.join("chapters/scan.pdf"), b"%PDF-1.4\n").unwrap();
    fs::write(raw_corpus.join("slides.pptx"), b"PK\x03\x04").unwrap();
    fs::write(raw_corpus.join(".git/HEAD"), b"ref: refs/heads/main\n").unwrap();
    fs::write(raw_corpus.join(".hidden.md"), b"ignored hidden").unwrap();

    let plugins = Arc::new(PluginRegistry::load(Some(&plugins_dir), true));
    let ctx = ToolContext {
        plugins,
        plugins_dir: Some(plugins_dir.clone()),
        ..ToolContext::default()
    };
    let tools = ToolRegistry::for_context(&ctx);
    let author_tool = tools.get("plugin_author").expect("plugin_author registered");
    assert_eq!(author_tool.access(), ToolAccess::WriteBranch);

    // System prompt includes plugin_author guidance when registered.
    let sys_prompt = build_thin_runtime_system_prompt_with_plugins(
        None,
        None,
        None,
        &tools.names(),
        None,
        ctx.plugins.format_skills_index_prompt().as_deref(),
    );
    assert!(sys_prompt.contains("builtin:plugin-author"));
    assert!(sys_prompt.contains("plugin_author"));

    // 1. list_plugins (initially empty)
    let list0 = author_tool
        .execute(json!({ "action": "list_plugins" }), &ctx)
        .await;
    assert!(!list0.is_error, "{}", list0.content);
    let list0_val: Value = serde_json::from_str(&list0.content).unwrap();
    assert_eq!(list0_val["count"], 0);

    // 2. write_file -> .claude-plugin/plugin.json
    let man_out = author_tool
        .execute(
            json!({
                "action": "write_file",
                "plugin_id": "synth-spec",
                "rel_path": ".claude-plugin/plugin.json",
                "content": serde_json::to_string_pretty(&json!({
                    "name": "synth-spec",
                    "version": "0.1.0",
                    "description": "合成测试专科插件",
                    "author": { "name": "Test Author" }
                })).unwrap()
            }),
            &ctx,
        )
        .await;
    assert!(!man_out.is_error, "{}", man_out.content);

    // 3. import_source (single file into target_subdir)
    let imp_single = author_tool
        .execute(
            json!({
                "action": "import_source",
                "plugin_id": "synth-spec",
                "from_path": single_file.to_string_lossy(),
                "target_subdir": "guidelines"
            }),
            &ctx,
        )
        .await;
    assert!(!imp_single.is_error, "{}", imp_single.content);
    let imp_single_val: Value = serde_json::from_str(&imp_single.content).unwrap();
    assert_eq!(imp_single_val["imported_count"], 1);
    assert_eq!(imp_single_val["skipped_non_text"], 0);
    assert_eq!(
        imp_single_val["files"][0]["rel_path"],
        "guidelines/single_guideline.txt"
    );
    assert_eq!(imp_single_val["files"][0]["sha256"], single_sha);
    assert_eq!(imp_single_val["files"][0]["bytes"], single_bytes.len());
    let copied_single =
        fs::read(plugins_dir.join("synth-spec/sources/guidelines/single_guideline.txt")).unwrap();
    assert_eq!(copied_single, single_bytes);

    // 4. import_source (mixed directory -> byte-exact copy + skip binaries & hidden)
    let imp_dir = author_tool
        .execute(
            json!({
                "action": "import_source",
                "plugin_id": "synth-spec",
                "from_path": raw_corpus.to_string_lossy()
            }),
            &ctx,
        )
        .await;
    assert!(!imp_dir.is_error, "{}", imp_dir.content);
    let imp_dir_val: Value = serde_json::from_str(&imp_dir.content).unwrap();
    assert_eq!(imp_dir_val["imported_count"], 1);
    assert_eq!(imp_dir_val["skipped_non_text"], 4);
    assert_eq!(imp_dir_val["files"][0]["rel_path"], "chapters/ch01.md");
    assert_eq!(imp_dir_val["files"][0]["sha256"], ch1_sha);
    assert!(!plugins_dir.join("synth-spec/sources/.git").exists());
    assert!(!plugins_dir.join("synth-spec/sources/chapters/scan.pdf").exists());

    // 5. write_file -> skills/eval-flow/SKILL.md
    let skill_out = author_tool
        .execute(
            json!({
                "action": "write_file",
                "plugin_id": "synth-spec",
                "rel_path": "skills/eval-flow/SKILL.md",
                "content": "---\nname: eval-flow\ndescription: '临床评估: 按先排查后分期原则执行'\n---\n\n# 评估工作法\n先查 `plugin:synth-spec/chapters/ch01.md`。\n"
            }),
            &ctx,
        )
        .await;
    assert!(!skill_out.is_error, "{}", skill_out.content);

    // 6. list_plugins now shows synth-spec
    let list1 = author_tool
        .execute(json!({ "action": "list_plugins" }), &ctx)
        .await;
    let list1_val: Value = serde_json::from_str(&list1.content).unwrap();
    assert_eq!(list1_val["count"], 1);
    assert_eq!(list1_val["plugins"][0]["name"], "synth-spec");
    assert_eq!(list1_val["plugins"][0]["source_file_count"], 2);

    // 7. Reload PluginRegistry + SourceRoot -> read_skill, search_source, verify_quote PASS!
    let reloaded_plugins = Arc::new(PluginRegistry::load(Some(&plugins_dir), true));
    let source_root = SourceRoot::from_mounts(None, reloaded_plugins.source_mounts().clone())
        .unwrap()
        .expect("mounted plugin sources");

    let reloaded_ctx = ToolContext {
        source_root: Some(source_root),
        plugins: reloaded_plugins,
        plugins_dir: Some(plugins_dir.clone()),
        ..ToolContext::default()
    };
    let reloaded_tools = ToolRegistry::for_context(&reloaded_ctx);

    let read_authored = reloaded_tools
        .get("read_skill")
        .unwrap()
        .execute(json!({ "name": "synth-spec:eval-flow" }), &reloaded_ctx)
        .await;
    assert!(!read_authored.is_error, "{}", read_authored.content);
    let read_val: Value = serde_json::from_str(&read_authored.content).unwrap();
    assert_eq!(
        read_val["description"],
        "临床评估: 按先排查后分期原则执行"
    );

    let search_out = reloaded_tools
        .get("search_source")
        .unwrap()
        .execute(json!({ "query": "排除颈髓压迫" }), &reloaded_ctx)
        .await;
    assert!(!search_out.is_error, "{}", search_out.content);
    let search_val: Value = serde_json::from_str(&search_out.content).unwrap();
    assert_eq!(
        search_val["matches"][0]["rel_path"],
        "plugin:synth-spec/chapters/ch01.md"
    );

    let verify_out = reloaded_tools
        .get("verify_quote")
        .unwrap()
        .execute(
            json!({
                "rel_path": "plugin:synth-spec/chapters/ch01.md",
                "quote": "特定体征出现时应先排除颈髓压迫。",
                "expected_sha256": ch1_sha
            }),
            &reloaded_ctx,
        )
        .await;
    assert!(!verify_out.is_error, "{}", verify_out.content);
    let verify_val: Value = serde_json::from_str(&verify_out.content).unwrap();
    assert_eq!(verify_val["status"], json!(CheckStatus::Pass));
}

#[tokio::test]
async fn plugin_author_blocks_write_file_into_sources_and_bounds_preview() {
    let tmp = TempDir::new("v03c_plugin_author_guards");
    let plugins_dir = tmp.path().join("plugins");

    let ctx = ToolContext {
        plugins: Arc::new(PluginRegistry::empty()),
        plugins_dir: Some(plugins_dir.clone()),
        ..ToolContext::default()
    };
    let tools = ToolRegistry::for_context(&ctx);
    let author_tool = tools.get("plugin_author").unwrap();

    // 1. Invariant 2: write_file MUST hard-block writing into sources/ (including case variants)
    for blocked in ["sources/fake.md", "Sources/sub/fake.md", "../outside.md"] {
        let out = author_tool
            .execute(
                json!({
                    "action": "write_file",
                    "plugin_id": "safe-id",
                    "rel_path": blocked,
                    "content": "forged clinical source"
                }),
                &ctx,
            )
            .await;
        assert!(out.is_error, "expected write_file block for '{blocked}'");
    }

    // 2. import_source with content field MUST be rejected
    let dummy_md = tmp.path().join("ok.md");
    fs::write(&dummy_md, "original").unwrap();
    let tamper_content = author_tool
        .execute(
            json!({
                "action": "import_source",
                "plugin_id": "safe-id",
                "from_path": dummy_md.to_string_lossy(),
                "content": "forged text"
            }),
            &ctx,
        )
        .await;
    assert!(tamper_content.is_error);

    // 3. Illegal plugin_id (builtin, empty, path separators)
    for bad_id in ["../escape", "a/b", "builtin", ""] {
        let out = author_tool
            .execute(
                json!({
                    "action": "write_file",
                    "plugin_id": bad_id,
                    "rel_path": ".claude-plugin/plugin.json",
                    "content": "{\"name\":\"valid\"}"
                }),
                &ctx,
            )
            .await;
        assert!(out.is_error, "expected error for plugin_id='{bad_id}'");
    }

    // 3. Single non-.md/.txt file rejected cleanly by import_source
    let single_pdf = tmp.path().join("book.pdf");
    fs::write(&single_pdf, b"%PDF-1.7\n").unwrap();
    let pdf_err = author_tool
        .execute(
            json!({
                "action": "import_source",
                "plugin_id": "safe-id",
                "from_path": single_pdf.to_string_lossy()
            }),
            &ctx,
        )
        .await;
    assert!(pdf_err.is_error);
    assert!(pdf_err.content.contains(".md / .txt"));

    // 4. >50 files directory returns bounded 50 preview + total_files
    let many_dir = tmp.path().join("many_chapters");
    fs::create_dir_all(&many_dir).unwrap();
    for i in 0..55 {
        fs::write(many_dir.join(format!("c_{i:02}.md")), format!("chapter {i}\n")).unwrap();
    }
    let many_out = author_tool
        .execute(
            json!({
                "action": "import_source",
                "plugin_id": "safe-id",
                "from_path": many_dir.to_string_lossy()
            }),
            &ctx,
        )
        .await;
    assert!(!many_out.is_error, "{}", many_out.content);
    let many_val: Value = serde_json::from_str(&many_out.content).unwrap();
    assert_eq!(many_val["imported_count"], 55);
    assert_eq!(many_val["total_files"], 55);
    assert_eq!(many_val["files_truncated"], true);
    assert_eq!(many_val["files"].as_array().unwrap().len(), 50);
}
