use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};
use tokio::net::TcpListener;

use clinical_os::config::{AppConfig, ProviderKind};
use clinical_os::provider::mock::MockProvider;
use clinical_os::server::{build_router, AppState};

fn fresh_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cos_v061_api_{label}_{}",
        uuid::Uuid::new_v4().simple()
    ));
    fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

async fn spawn_server(config: AppConfig) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let state = AppState::new(config, Arc::new(MockProvider::default()));
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback port");
    let addr = listener.local_addr().expect("local addr");
    let router = build_router(state);
    let handle = tokio::spawn(async move {
        axum::serve(listener, router).await.expect("serve router");
    });
    (addr, handle)
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build loopback http client")
}

#[tokio::test]
async fn timeline_export_and_delete_branch_http_lifecycle() {
    let data_dir = fresh_temp_dir("timeline_export");
    let (addr, handle) = spawn_server(AppConfig {
        provider: ProviderKind::Mock,
        model: "mock".to_string(),
        data_dir: Some(data_dir.clone()),
        ..AppConfig::default()
    })
    .await;
    let http = client();
    let base = format!("http://{addr}");

    // Create case
    let resp = http
        .post(format!("{base}/api/cases"))
        .json(&json!({ "name": "张测试" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body: Value = resp.json().await.unwrap();
    let case_id = body["case"]["case_id"].as_str().unwrap().to_string();
    let short_prefix: String = case_id.chars().take(8).collect();

    // Open visit-1, write a note, preview and merge as visit
    let resp = http
        .post(format!("{base}/api/cases/{case_id}/branches"))
        .json(&json!({ "name": "visit-1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = http
        .post(format!("{base}/api/cases/{case_id}/branches/visit-1/files"))
        .json(&json!({
            "path": "notes/visit.md",
            "content": "初诊记录：左膝疼痛 3 天。\n",
            "message": "draft visit-1"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let preview: Value = http
        .post(format!(
            "{base}/api/cases/{case_id}/branches/visit-1/preview"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let branch_head = preview["preview"]["branch_head"].as_str().unwrap();
    let main_head = preview["preview"]["main_head"].as_str().unwrap();

    let merge1: Value = http
        .post(format!(
            "{base}/api/cases/{case_id}/branches/visit-1/merge"
        ))
        .json(&json!({
            "expected_branch_head": branch_head,
            "expected_main_head": main_head,
            "kind": "visit",
            "occurred_at": "2026-12-10",
            "subject": "初诊记录",
            "confirmed_by": "tester",
            "acknowledge_unverified": true,
            "delete_branch": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(merge1["ok"], true);
    let first_main_oid = merge1["outcome"]["merge_commit_oid"]
        .as_str()
        .unwrap()
        .to_string();

    // Open corr-1, update note, merge as red-ink correction referencing first_main_oid
    let resp = http
        .post(format!("{base}/api/cases/{case_id}/branches"))
        .json(&json!({ "name": "corr-1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let resp = http
        .post(format!("{base}/api/cases/{case_id}/branches/corr-1/files"))
        .json(&json!({
            "path": "notes/visit.md",
            "content": "红字更正：实为右膝疼痛 3 天。\n",
            "message": "draft corr-1"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let preview2: Value = http
        .post(format!(
            "{base}/api/cases/{case_id}/branches/corr-1/preview"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let merge2: Value = http
        .post(format!("{base}/api/cases/{case_id}/branches/corr-1/merge"))
        .json(&json!({
            "expected_branch_head": preview2["preview"]["branch_head"].as_str().unwrap(),
            "expected_main_head": preview2["preview"]["main_head"].as_str().unwrap(),
            "kind": "correction",
            "occurred_at": "2026-12-11",
            "corrects_commit": first_main_oid,
            "subject": "更正患侧为右膝",
            "confirmed_by": "tester",
            "acknowledge_unverified": true,
            "delete_branch": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(merge2["ok"], true);

    // 1. GET /api/cases/{short_prefix}/timeline returns canonical UUID and correction chain
    let tl_resp = http
        .get(format!("{base}/api/cases/{short_prefix}/timeline"))
        .send()
        .await
        .unwrap();
    assert_eq!(tl_resp.status(), StatusCode::OK);
    let tl: Value = tl_resp.json().await.unwrap();
    assert_eq!(tl["ok"], true);
    assert_eq!(tl["case_id"], case_id);
    let entries = tl["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["effective"], false);
    assert_eq!(entries[0]["corrected_by"].as_array().unwrap().len(), 1);
    assert_eq!(entries[1]["effective"], true);
    assert_eq!(entries[1]["kind"], "correction");

    // 2. GET /api/cases/{id}/export returns deterministic main markdown
    let exp_resp = http
        .get(format!("{base}/api/cases/{case_id}/export"))
        .send()
        .await
        .unwrap();
    assert_eq!(exp_resp.status(), StatusCode::OK);
    let exp: Value = exp_resp.json().await.unwrap();
    assert_eq!(exp["ok"], true);
    assert_eq!(exp["case_id"], case_id);
    assert_eq!(exp["file_count"], 1);
    assert_eq!(exp["filename"], format!("{short_prefix}-main.md"));
    let md = exp["markdown"].as_str().unwrap();
    assert!(md.starts_with("# Clinical-OS · main\n"));
    assert!(md.contains("## notes/visit.md"));
    assert!(md.contains("红字更正：实为右膝疼痛 3 天。"));

    // 3. DELETE /api/cases/{id}/branches/{branch}
    let resp = http
        .post(format!("{base}/api/cases/{case_id}/branches"))
        .json(&json!({ "name": "scratch-exp" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);

    let del_resp = http
        .delete(format!("{base}/api/cases/{case_id}/branches/scratch-exp"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);
    let del: Value = del_resp.json().await.unwrap();
    assert_eq!(del["ok"], true);
    assert_eq!(del["branch"], "scratch-exp");
    assert_eq!(del["deleted"], true);

    // Deleting protected main is rejected
    let del_main = http
        .delete(format!("{base}/api/cases/{case_id}/branches/main"))
        .send()
        .await
        .unwrap();
    assert_ne!(del_main.status(), StatusCode::OK);

    // Invalid case_id format returns 400; valid UUID that does not exist returns 404
    let bad_tl = http
        .get(format!("{base}/api/cases/nonexistent-case/timeline"))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_tl.status(), StatusCode::BAD_REQUEST);
    let missing_id = "00000000-0000-4000-8000-000000000000";
    let missing_tl = http
        .get(format!("{base}/api/cases/{missing_id}/timeline"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_tl.status(), StatusCode::NOT_FOUND);
    let missing_exp = http
        .get(format!("{base}/api/cases/{missing_id}/export"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_exp.status(), StatusCode::NOT_FOUND);

    handle.abort();
    let _ = fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn source_mounts_http_crud_and_error_bounds() {
    let data_dir = fresh_temp_dir("mounts_data");
    let src_dir = fresh_temp_dir("mounts_src");
    fs::write(src_dir.join("guideline.md"), "测试指南内容\n").unwrap();

    let (addr, handle) = spawn_server(AppConfig {
        provider: ProviderKind::Mock,
        model: "mock".to_string(),
        data_dir: Some(data_dir.clone()),
        ..AppConfig::default()
    })
    .await;
    let http = client();
    let base = format!("http://{addr}");

    // Initial empty mounts
    let list0: Value = http
        .get(format!("{base}/api/sources/mounts"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list0["ok"], true);
    assert_eq!(list0["mounts"]["saved_mounts"].as_array().unwrap().len(), 0);

    // Mount valid directory
    let add_resp = http
        .post(format!("{base}/api/sources/mounts"))
        .json(&json!({
            "path": src_dir.to_string_lossy(),
            "alias": "ortho"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(add_resp.status(), StatusCode::CREATED);
    let added: Value = add_resp.json().await.unwrap();
    assert_eq!(added["ok"], true);
    assert_eq!(added["mount"]["alias"], "ortho");
    assert_eq!(added["mount"]["available"], true);
    assert_eq!(added["mount"]["file_count"], 1);
    assert_eq!(added["mounts"]["saved_mounts"].as_array().unwrap().len(), 1);

    // Reject nonexistent directory
    let bad_resp = http
        .post(format!("{base}/api/sources/mounts"))
        .json(&json!({
            "path": data_dir.join("does-not-exist").to_string_lossy(),
            "alias": "bad"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);

    // Remove mount
    let rm_resp = http
        .delete(format!("{base}/api/sources/mounts/ortho"))
        .send()
        .await
        .unwrap();
    assert_eq!(rm_resp.status(), StatusCode::OK);
    let rm: Value = rm_resp.json().await.unwrap();
    assert_eq!(rm["ok"], true);
    assert_eq!(rm["alias"], "ortho");
    assert!(rm["removed_path"].as_str().is_some_and(|p| !p.is_empty()));
    assert_eq!(rm["mounts"]["saved_mounts"].as_array().unwrap().len(), 0);

    // Removing again returns 404
    let rm_again = http
        .delete(format!("{base}/api/sources/mounts/ortho"))
        .send()
        .await
        .unwrap();
    assert_eq!(rm_again.status(), StatusCode::NOT_FOUND);

    handle.abort();
    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&src_dir);
}

#[tokio::test]
async fn doctor_endpoint_is_read_only_and_never_creates_cases_dir() {
    let data_dir = fresh_temp_dir("doctor_ro");
    let cases_dir = data_dir.join("cases");
    assert!(!cases_dir.exists());

    let (addr, handle) = spawn_server(AppConfig {
        provider: ProviderKind::Mock,
        model: "mock".to_string(),
        data_dir: Some(data_dir.clone()),
        ..AppConfig::default()
    })
    .await;
    let http = client();
    let base = format!("http://{addr}");

    let resp = http.get(format!("{base}/api/doctor")).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let report: Value = resp.json().await.unwrap();
    assert_eq!(report["provider"]["provider"], "mock");
    assert!(report["sources"].is_object());
    assert!(report["plugins"].is_object());
    assert_eq!(report["clinician"]["exists"], false);
    assert_eq!(
        report["clinician"]["clinician_instructions_snapshot_taken"],
        false
    );
    assert_eq!(report["cases"]["cases"].as_array().unwrap().len(), 0);
    assert!(!cases_dir.exists(), "GET /api/doctor must not create cases dir");

    handle.abort();
    let _ = fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn clinician_instructions_get_put_clear_and_no_hot_reload() {
    // Without data_dir: PUT returns 503
    let (addr_no_dir, handle_no_dir) = spawn_server(AppConfig {
        provider: ProviderKind::Mock,
        model: "mock".to_string(),
        data_dir: None,
        ..AppConfig::default()
    })
    .await;
    let http = client();
    let put_503 = http
        .put(format!("http://{addr_no_dir}/api/clinician"))
        .json(&json!({ "content": "偏好极简回答" }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_503.status(), StatusCode::SERVICE_UNAVAILABLE);
    handle_no_dir.abort();

    // With data_dir: verify snapshot isolation and clear semantics
    let data_dir = fresh_temp_dir("clinician_rw");
    let (addr, handle) = spawn_server(AppConfig {
        provider: ProviderKind::Mock,
        model: "mock".to_string(),
        data_dir: Some(data_dir.clone()),
        ..AppConfig::default()
    })
    .await;
    let base = format!("http://{addr}");

    let get0: Value = http
        .get(format!("{base}/api/clinician?session_id=s-lock"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(get0["exists"], false);
    assert!(get0["content"].is_null());
    assert_eq!(get0["clinician_instructions_snapshot_taken"], false);

    // Run one turn on session s-lock to lock its static prefix snapshot (without CLINICIAN.md)
    let chat_resp = http
        .post(format!("{base}/api/chat"))
        .json(&json!({ "message": "你好", "session_id": "s-lock" }))
        .send()
        .await
        .unwrap();
    assert_eq!(chat_resp.status(), StatusCode::OK);
    let _ = chat_resp.text().await.unwrap();

    // Write CLINICIAN.md via PUT
    let put_resp = http
        .put(format!("{base}/api/clinician"))
        .json(&json!({ "content": "回答请使用极简要点。\n" }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_resp.status(), StatusCode::OK);
    let put_body: Value = put_resp.json().await.unwrap();
    assert_eq!(put_body["ok"], true);
    assert_eq!(put_body["exists"], true);
    assert_eq!(put_body["cleared"], false);
    assert_eq!(put_body["requires_new_session"], true);

    // Existing session snapshot remains unloaded (no hot reload)
    let get_locked: Value = http
        .get(format!("{base}/api/clinician?session_id=s-lock"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(get_locked["exists"], true);
    assert_eq!(get_locked["content"], "回答请使用极简要点。\n");
    assert_eq!(get_locked["clinician_instructions_snapshot_taken"], true);
    assert_eq!(get_locked["clinician_instructions_loaded"], false);

    // Blank content clears and removes file to prevent false-positive exists=true
    let clear_resp = http
        .put(format!("{base}/api/clinician"))
        .json(&json!({ "content": "   \n\t " }))
        .send()
        .await
        .unwrap();
    assert_eq!(clear_resp.status(), StatusCode::OK);
    let cleared: Value = clear_resp.json().await.unwrap();
    assert_eq!(cleared["exists"], false);
    assert_eq!(cleared["cleared"], true);
    assert_eq!(cleared["bytes"], 0);
    assert!(!data_dir.join("CLINICIAN.md").exists());

    handle.abort();
    let _ = fs::remove_dir_all(&data_dir);
}

#[tokio::test]
async fn mcp_reload_and_local_tauri_cors_policy() {
    let data_dir = fresh_temp_dir("mcp_cors");
    let (addr, handle) = spawn_server(AppConfig {
        provider: ProviderKind::Mock,
        model: "mock".to_string(),
        data_dir: Some(data_dir.clone()),
        ..AppConfig::default()
    })
    .await;
    let http = client();
    let base = format!("http://{addr}");

    // POST /api/mcp/reload
    let reload_resp = http
        .post(format!("{base}/api/mcp/reload"))
        .send()
        .await
        .unwrap();
    assert_eq!(reload_resp.status(), StatusCode::OK);
    let reload: Value = reload_resp.json().await.unwrap();
    assert_eq!(reload["ok"], true);
    assert!(reload["mcp"].is_object());

    // Allowed loopback & Tauri origins pass OPTIONS preflight and GET
    for origin in [
        "http://localhost:5173",
        "http://127.0.0.1:1420",
        "tauri://localhost",
        "https://tauri.localhost",
    ] {
        let preflight = http
            .request(reqwest::Method::OPTIONS, format!("{base}/api/health"))
            .header("Origin", origin)
            .header("Access-Control-Request-Method", "POST")
            .send()
            .await
            .unwrap();
        assert_eq!(preflight.status(), StatusCode::NO_CONTENT, "origin={origin}");
        assert_eq!(
            preflight
                .headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some(origin)
        );
        assert!(preflight.headers().contains_key("access-control-allow-methods"));

        let get_resp = http
            .get(format!("{base}/api/health"))
            .header("Origin", origin)
            .send()
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        assert_eq!(
            get_resp
                .headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some(origin)
        );
    }

    // Untrusted external or lookalike origins never receive ACAO
    for bad_origin in ["https://evil.example", "http://localhost.evil.com"] {
        let get_resp = http
            .get(format!("{base}/api/health"))
            .header("Origin", bad_origin)
            .send()
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        assert!(
            get_resp
                .headers()
                .get("access-control-allow-origin")
                .is_none(),
            "unexpected ACAO for {bad_origin}"
        );
    }

    handle.abort();
    let _ = fs::remove_dir_all(&data_dir);
}
