use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::Value;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("clinical_os_cli_{tag}_{}", uuid::Uuid::new_v4()));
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

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_clinical-os")
}

#[test]
fn cli_atomic_subcommands_case_branch_review_merge_and_gate_exit_codes() {
    let tmp = TempDir::new("subcmds");
    let data_dir = tmp.path().join("data");
    let source_dir = tmp.path().join("sources");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(
        source_dir.join("guideline.md"),
        "颈椎病神经根型常表现为上肢放射性麻木。\n",
    )
    .unwrap();

    // 1. case create --json
    let out = Command::new(bin_path())
        .args([
            "--data-dir",
            data_dir.to_str().unwrap(),
            "case",
            "create",
            "张某门诊",
            "--json",
        ])
        .output()
        .expect("run case create");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let created: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(created["ok"], true);
    let case_id = created["case"]["case_id"].as_str().unwrap().to_string();
    let short_id = &case_id[..8];

    // 2. case list & case show using 8-char short prefix
    let list_out = Command::new(bin_path())
        .args(["--data-dir", data_dir.to_str().unwrap(), "case", "list", "--json"])
        .output()
        .unwrap();
    assert!(list_out.status.success());
    let list_json: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    assert_eq!(list_json["cases"].as_array().unwrap().len(), 1);

    let show_out = Command::new(bin_path())
        .args([
            "--data-dir",
            data_dir.to_str().unwrap(),
            "case",
            "show",
            short_id,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(show_out.status.success());
    let show_json: Value = serde_json::from_slice(&show_out.stdout).unwrap();
    assert_eq!(show_json["case"]["case_id"], case_id);

    // 3. branch create & branch list
    let br_out = Command::new(bin_path())
        .args([
            "--data-dir",
            data_dir.to_str().unwrap(),
            "branch",
            "create",
            "--case",
            short_id,
            "visit-cli-1",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(br_out.status.success(), "stderr: {}", String::from_utf8_lossy(&br_out.stderr));

    // Write a pure clinical note on the branch using CaseRepo directly, then review & merge via CLI
    let cases_dir = data_dir.join("cases");
    let case_repo_path = fs::read_dir(&cases_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.join(".git").exists())
        .unwrap();
    let repo = clinical_os::ledger::CaseRepo::open(&case_repo_path).unwrap();
    let handle = repo.branch_handle("visit-cli-1").unwrap();
    let head0 = handle.head_oid().unwrap();
    let head1 = handle
        .write_file(head0, "note.md", "首诊记录：上肢麻木待查。\n", "add note")
        .unwrap();

    // 4. review --json (0-check pure clinical note -> UNVERIFIED 0/0/0)
    let rev_out = Command::new(bin_path())
        .args([
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--source-dir",
            source_dir.to_str().unwrap(),
            "review",
            "--case",
            short_id,
            "--branch",
            "visit-cli-1",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(rev_out.status.success());
    let rev_json: Value = serde_json::from_slice(&rev_out.stdout).unwrap();
    assert_eq!(rev_json["ok"], true);
    assert_eq!(rev_json["preview"]["report"]["overall_status"], "UNVERIFIED");
    assert_eq!(rev_json["preview"]["report"]["results"].as_array().unwrap().len(), 0);

    // 5. Record a FAIL verify_quote claim in the branch proposal -> merge MUST hard-block (exit code 3)
    handle
        .save_merge_proposal_draft(
            clinical_os::ledger::ClinicalKind::Visit,
            "2026-12-16T09:00:00Z",
            None,
            "首诊过账",
            head1.to_string(),
            vec![clinical_os::ledger::CheckSpec::VerifyQuote {
                id: "q-bad".into(),
                rel_path: "guideline.md".into(),
                quote: "原文根本不存在的假引文".into(),
                expected_sha256: None,
            }],
        )
        .unwrap();

    let fail_merge = Command::new(bin_path())
        .args([
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--source-dir",
            source_dir.to_str().unwrap(),
            "merge",
            "--case",
            short_id,
            "--branch",
            "visit-cli-1",
            "--kind",
            "visit",
            "--occurred-at",
            "2026-12-16",
            "--subject",
            "首诊过账",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(fail_merge.status.code(), Some(3), "expected FAIL exit code 3");
    let fail_json: Value = serde_json::from_slice(&fail_merge.stdout).unwrap();
    assert_eq!(fail_json["ok"], false);
    assert_eq!(fail_json["code"], "verification_failed_blocked");

    // 6. Yellow-light UNVERIFIED (missing source) on a new branch -> requires --ack-unverified (exit code 4)
    let main0 = repo.main_head_oid().unwrap();
    let br_yellow = repo.create_branch("visit-yellow", main0).unwrap();
    let yh = br_yellow
        .write_file(main0, "yellow.md", "引用缺失源。\n", "draft")
        .unwrap();
    br_yellow
        .save_merge_proposal_draft(
            clinical_os::ledger::ClinicalKind::Visit,
            "2026-12-16T09:10:00Z",
            None,
            "黄灯草稿",
            yh.to_string(),
            vec![clinical_os::ledger::CheckSpec::VerifyQuote {
                id: "q-missing".into(),
                rel_path: "missing.md".into(),
                quote: "任意".into(),
                expected_sha256: None,
            }],
        )
        .unwrap();

    let unack_merge = Command::new(bin_path())
        .args([
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--source-dir",
            source_dir.to_str().unwrap(),
            "merge",
            "--case",
            short_id,
            "--branch",
            "visit-yellow",
            "--kind",
            "visit",
            "--occurred-at",
            "2026-12-16",
            "--subject",
            "黄灯未确认",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        unack_merge.status.code(),
        Some(4),
        "expected UNVERIFIED ack-required exit code 4"
    );
    let unack_json: Value = serde_json::from_slice(&unack_merge.stdout).unwrap();
    assert_eq!(unack_json["code"], "unverified_requires_ack");

    // With --ack-unverified -> succeeds!
    let ack_merge = Command::new(bin_path())
        .args([
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--source-dir",
            source_dir.to_str().unwrap(),
            "merge",
            "--case",
            short_id,
            "--branch",
            "visit-yellow",
            "--kind",
            "visit",
            "--occurred-at",
            "2026-12-16",
            "--subject",
            "黄灯知情强合",
            "--ack-unverified",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        ack_merge.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ack_merge.stderr)
    );
    let ack_json: Value = serde_json::from_slice(&ack_merge.stdout).unwrap();
    assert_eq!(ack_json["ok"], true);
    assert_eq!(ack_json["outcome"]["branch_deleted"], true);

    // 7. history --json shows posted commit on main
    let hist_out = Command::new(bin_path())
        .args([
            "--data-dir",
            data_dir.to_str().unwrap(),
            "history",
            "--case",
            short_id,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(hist_out.status.success());
    let hist_json: Value = serde_json::from_slice(&hist_out.stdout).unwrap();
    assert_eq!(hist_json["history"].as_array().unwrap().len(), 2);
}

#[test]
fn cli_headless_p_supports_text_json_stream_json_and_continue_resume() {
    let tmp = TempDir::new("headless");
    let data_dir = tmp.path().join("data");

    // 1. stream-json with [tool-calc] emits ToolCallStarted, ToolCallResult, ContentDelta, Done
    let sj_out = Command::new(bin_path())
        .args([
            "--provider",
            "mock",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "-p",
            "[tool-calc] 计算 JOA 改善率",
            "--session",
            "sess-headless-1",
            "--output-format",
            "stream-json",
        ])
        .output()
        .unwrap();
    assert!(sj_out.status.success(), "stderr: {}", String::from_utf8_lossy(&sj_out.stderr));
    let stdout_str = String::from_utf8_lossy(&sj_out.stdout);
    let events: Vec<Value> = stdout_str
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).expect("valid NDJSON event"))
        .collect();
    assert!(events.iter().any(|e| e["type"] == "tool_call_started"));
    assert!(events.iter().any(|e| e["type"] == "tool_call_result"));
    assert!(events.iter().any(|e| e["type"] == "content_delta"));
    assert_eq!(events.last().unwrap()["type"], "done");

    // 2. --continue + --output-format json resumes the saved session (history_turns > 1)
    let cont_out = Command::new(bin_path())
        .args([
            "--provider",
            "mock",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--continue",
            "-p",
            "继续随访",
            "--output-format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(cont_out.status.success());
    let cont_json: Value = serde_json::from_slice(&cont_out.stdout).unwrap();
    assert_eq!(cont_json["ok"], true);
    assert_eq!(cont_json["session_id"], "sess-headless-1");
    assert!(!cont_json["content"].as_str().unwrap().is_empty());

    // 3. --resume + --output-format text
    let res_out = Command::new(bin_path())
        .args([
            "--provider",
            "mock",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--resume",
            "sess-headless-1",
            "-p",
            "再确认一次",
            "--output-format",
            "text",
            "--color",
            "never",
        ])
        .output()
        .unwrap();
    assert!(res_out.status.success());
    let text = String::from_utf8_lossy(&res_out.stdout);
    assert!(!text.trim().is_empty());

    // 4. Missing API key on remote provider in headless mode returns non-zero exit code 2
    let bad_out = Command::new(bin_path())
        .args([
            "--provider",
            "openai-chat",
            "--api-key-env",
            "NONEXISTENT_KEY_VAR_XYZ_999",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "-p",
            "hello",
            "--output-format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_out.status.code(), Some(2));
    let bad_json: Value = serde_json::from_slice(&bad_out.stdout).unwrap();
    assert_eq!(bad_json["ok"], false);
}

#[test]
fn cli_headless_stream_json_broken_pipe_exits_zero_without_panic() {
    let tmp = TempDir::new("broken_pipe");
    let data_dir = tmp.path().join("data");

    let mut child = Command::new(bin_path())
        .args([
            "--provider",
            "mock",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "-p",
            "[tool-calc] 计算 JOA 改善率",
            "--output-format",
            "stream-json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn headless stream-json");

    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = BufReader::new(stdout);
    let mut first_line = String::new();
    reader.read_line(&mut first_line).expect("read first stream-json line");
    assert!(
        serde_json::from_str::<Value>(first_line.trim()).is_ok(),
        "unexpected first stream-json line: {first_line:?}"
    );
    // Close the read end immediately so the child's next stdout write hits BrokenPipe.
    drop(reader);

    let output = child.wait_with_output().expect("wait for child exit");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "expected clean exit 0 on BrokenPipe, stderr={stderr}"
    );
    assert!(!stderr.contains("panicked"), "stderr contained panic: {stderr}");
}

#[test]
fn cli_serve_port_zero_binds_ephemeral_port_and_prints_url() {
    let tmp = TempDir::new("serve0");
    let data_dir = tmp.path().join("data");

    let mut child = Command::new(bin_path())
        .args([
            "serve",
            "--port",
            "0",
            "--provider",
            "mock",
            "--data-dir",
            data_dir.to_str().unwrap(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn serve --port 0");

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read handshake line");
    let _ = child.kill();
    let _ = child.wait();

    assert!(
        line.starts_with("Clinical-OS listening on http://127.0.0.1:"),
        "unexpected serve handshake line: {line:?}"
    );
    let port_str = line
        .trim()
        .rsplit(':')
        .next()
        .expect("port suffix");
    let port: u16 = port_str.parse().expect("valid u16 port");
    assert!(port > 0, "ephemeral port must be non-zero");
}

#[test]
fn cli_unconfigured_headless_exits_with_code_2_without_mock_fallback() {
    let tmp = TempDir::new("unconfigured_headless");
    let data_dir = tmp.path().join("data");
    let empty_cwd = tmp.path().join("empty_cwd");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&empty_cwd).unwrap();

    let out = Command::new(bin_path())
        .current_dir(&empty_cwd)
        .env_remove("CLINICAL_OS_PROVIDER")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .args([
            "--data-dir",
            data_dir.to_str().unwrap(),
            "-p",
            "hi",
        ])
        .output()
        .expect("run unconfigured headless -p");

    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit code 2, got {:?}, stdout={}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("尚未配置") || stderr.contains("--provider mock"),
        "unexpected stderr: {stderr}"
    );
}
