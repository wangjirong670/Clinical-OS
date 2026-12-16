use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::ProviderKind;
use crate::provider::http_util::build_http_client;

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PROBED_MODELS: usize = 100;
const MAX_PROBE_ERROR_BYTES: usize = 16 * 1024;
const MAX_PROBE_ERROR_CHARS: usize = 300;
const ANTHROPIC_VERSION: &str = "2023-06-01";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelMetadata {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default)]
    pub input_modalities: Vec<String>,
    #[serde(default)]
    pub output_modalities: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderProbeResult {
    pub reachable: bool,
    pub models: Vec<ModelMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_model: Option<ModelMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ProviderProbeResult {
    fn err(message: impl Into<String>) -> Self {
        Self {
            reachable: false,
            models: Vec::new(),
            matched_model: None,
            error: Some(message.into()),
        }
    }
}

/// Probes upstream `{base_url}/models` once (5s timeout, no retries) and parses model metadata.
/// `ProviderKind::Mock` returns a deterministic offline response without issuing HTTP requests.
pub async fn probe_models(
    provider: ProviderKind,
    base_url: &str,
    api_key: Option<&str>,
    target_model: Option<&str>,
) -> ProviderProbeResult {
    let target = target_model
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if provider == ProviderKind::Mock {
        let mock_meta = ModelMetadata {
            id: "mock".to_string(),
            display_name: Some("Local Mock Provider".to_string()),
            context_window: Some(128_000),
            max_output_tokens: Some(8_192),
            input_modalities: vec!["text".to_string()],
            output_modalities: vec!["text".to_string()],
        };
        let matched_model = target
            .filter(|&t| t == mock_meta.id)
            .map(|_| mock_meta.clone());
        return ProviderProbeResult {
            reachable: true,
            models: vec![mock_meta],
            matched_model,
            error: None,
        };
    }

    let trimmed_base = base_url.trim().trim_end_matches('/');
    if trimmed_base.is_empty() {
        return ProviderProbeResult::err("base_url 不能为空");
    }

    let client = match build_http_client(trimmed_base) {
        Ok(c) => c,
        Err(err) => return ProviderProbeResult::err(format!("构造 HTTP 客户端失败: {err}")),
    };

    let url = format!("{trimmed_base}/models");
    let mut req = client.get(&url).timeout(PROBE_TIMEOUT);

    let key = api_key.map(str::trim).filter(|s| !s.is_empty());
    match provider {
        ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses => {
            if let Some(k) = key {
                req = req.bearer_auth(k);
            }
        }
        ProviderKind::AnthropicMessages => {
            req = req.header("anthropic-version", ANTHROPIC_VERSION);
            if let Some(k) = key {
                req = req.header("x-api-key", k);
            }
        }
        ProviderKind::Mock => unreachable!(),
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(err) => return ProviderProbeResult::err(format!("连接 {url} 失败: {err}")),
    };

    let status = resp.status();
    if !status.is_success() {
        let snippet = read_error_snippet(resp).await;
        let msg = match snippet {
            Some(s) => format!("HTTP {}: {s}", status.as_u16()),
            None => format!("HTTP {}", status.as_u16()),
        };
        return ProviderProbeResult::err(msg);
    }

    let body = match resp.bytes().await {
        Ok(b) => b,
        Err(err) => return ProviderProbeResult::err(format!("读取响应失败: {err}")),
    };

    let value: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(err) => return ProviderProbeResult::err(format!("响应 JSON 解析失败: {err}")),
    };

    let mut models = match parse_models_value(&value) {
        Ok(list) => list,
        Err(msg) => return ProviderProbeResult::err(msg),
    };

    models.sort_by(|a, b| a.id.cmp(&b.id));
    let matched_model = target.and_then(|t| models.iter().find(|m| m.id == t).cloned());
    models.truncate(MAX_PROBED_MODELS);

    ProviderProbeResult {
        reachable: true,
        models,
        matched_model,
        error: None,
    }
}

async fn read_error_snippet(mut resp: reqwest::Response) -> Option<String> {
    let mut buf = Vec::new();
    while buf.len() < MAX_PROBE_ERROR_BYTES {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = MAX_PROBE_ERROR_BYTES - buf.len();
                let take = chunk.len().min(remaining);
                buf.extend_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(MAX_PROBE_ERROR_CHARS).collect();
    if trimmed.chars().count() > MAX_PROBE_ERROR_CHARS {
        Some(format!("{truncated}..."))
    } else {
        Some(truncated)
    }
}

fn parse_models_value(root: &Value) -> Result<Vec<ModelMetadata>, String> {
    let items = if let Some(arr) = root.as_array() {
        arr
    } else if let Some(arr) = root.get("data").and_then(Value::as_array) {
        arr
    } else {
        return Err("响应 JSON 缺少模型列表数组（预期 {\"data\": [...]} 或顶层 [...]）".to_string());
    };

    let mut models = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id) = first_non_empty_str(obj, &["id"]) else {
            continue;
        };
        let display_name = first_non_empty_str(obj, &["name", "display_name"]);
        let context_window = first_positive_u64(
            obj,
            &[
                "context_window",
                "context_length",
                "max_context_length",
                "max_model_len",
                "max_input_tokens",
                "input_token_limit",
            ],
        );
        let max_output_tokens = first_positive_u64(
            obj,
            &[
                "max_output_tokens",
                "max_completion_tokens",
                "max_tokens",
                "output_token_limit",
            ],
        );
        let input_modalities = parse_modalities(obj, "input_modalities");
        let output_modalities = parse_modalities(obj, "output_modalities");

        models.push(ModelMetadata {
            id,
            display_name,
            context_window,
            max_output_tokens,
            input_modalities,
            output_modalities,
        });
    }
    Ok(models)
}

fn first_non_empty_str(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = obj.get(*key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn first_positive_u64(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<u64> {
    for key in keys {
        let Some(val) = obj.get(*key) else {
            continue;
        };
        if let Some(n) = val.as_u64().filter(|&n| n > 0) {
            return Some(n);
        }
        if let Some(s) = val.as_str() {
            if let Ok(n) = s.trim().parse::<u64>() {
                if n > 0 {
                    return Some(n);
                }
            }
        }
    }
    None
}

fn parse_modalities(obj: &serde_json::Map<String, Value>, field: &str) -> Vec<String> {
    let arr = obj
        .get(field)
        .and_then(Value::as_array)
        .or_else(|| {
            obj.get("architecture")
                .and_then(|arch| arch.get(field))
                .and_then(Value::as_array)
        });
    let Some(arr) = arr else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn mock_provider_probe_returns_offline_metadata() {
        let res = probe_models(ProviderKind::Mock, "http://unused", None, Some("mock")).await;
        assert!(res.reachable);
        assert!(res.error.is_none());
        assert_eq!(res.models.len(), 1);
        assert_eq!(res.models[0].id, "mock");
        assert_eq!(res.models[0].context_window, Some(128_000));
        assert_eq!(res.matched_model.as_ref().map(|m| m.id.as_str()), Some("mock"));
    }

    #[test]
    fn parses_top_level_array_and_architecture_modalities() {
        let raw = json!([
            {
                "id": "z-model",
                "display_name": "Z Model",
                "max_model_len": 32768,
                "max_tokens": 4096,
                "architecture": {
                    "input_modalities": ["text", "image"],
                    "output_modalities": ["text"]
                }
            },
            {
                "id": "a-model",
                "name": "A Model",
                "context_length": 0,
                "input_token_limit": 65536,
                "output_token_limit": 8192
            }
        ]);
        let mut parsed = parse_models_value(&raw).unwrap();
        parsed.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "a-model");
        assert_eq!(parsed[0].display_name.as_deref(), Some("A Model"));
        assert_eq!(parsed[0].context_window, Some(65536));
        assert_eq!(parsed[0].max_output_tokens, Some(8192));
        assert_eq!(parsed[1].id, "z-model");
        assert_eq!(parsed[1].context_window, Some(32768));
        assert_eq!(parsed[1].max_output_tokens, Some(4096));
        assert_eq!(parsed[1].input_modalities, vec!["text", "image"]);
        assert_eq!(parsed[1].output_modalities, vec!["text"]);
    }
}
