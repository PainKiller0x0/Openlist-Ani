//! Shared OpenAI/Anthropic HTTP client used by metadata hints and Settings checks.

use std::time::{Duration, Instant};

use reqwest::{Client, StatusCode, Url};
use serde::Serialize;
use serde_json::{Value, json};
use thiserror::Error;

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const TEST_MAX_TOKENS: u32 = 16;
const TEST_PROMPT: &str = "Reply with the single word OK and nothing else.";
const PREVIEW_LIMIT: usize = 80;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LlmEndpoint {
    pub provider_type: String,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LlmOverrides {
    pub provider_type: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
}

// Do not retain reqwest/TOML errors: their URLs or source snippets can contain keys.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum LlmError {
    #[error("LLM URL must be a complete HTTP(S) URL")]
    InvalidUrl,
    #[error("unsupported LLM provider")]
    UnsupportedProvider,
    #[error("LLM request failed")]
    Request,
    #[error("LLM request timed out")]
    Timeout,
    #[error("LLM network request failed")]
    Network,
    #[error("invalid or oversized LLM response")]
    InvalidResponse,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct LlmTestResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub model: String,
    pub provider_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub fn resolve_endpoint(
    saved: &LlmEndpoint,
    overrides: &LlmOverrides,
) -> Result<LlmEndpoint, String> {
    let provider_type = first_non_empty(
        overrides.provider_type.as_deref(),
        saved.provider_type.as_str(),
    );
    let provider_type = if provider_type.is_empty() {
        "openai".to_string()
    } else {
        provider_type
    };
    let base_url = first_non_empty(overrides.base_url.as_deref(), saved.base_url.as_str());
    let model = first_non_empty(overrides.model.as_deref(), saved.model.as_str());
    let api_key = first_non_empty(overrides.api_key.as_deref(), saved.api_key.as_str());

    if base_url.is_empty() {
        return Err("请填写 LLM Base URL".to_string());
    }
    if model.is_empty() {
        return Err("请填写 LLM 模型名称".to_string());
    }
    if api_key.is_empty() {
        return Err("请填写 API Key，或先保存已配置的密钥后再测试".to_string());
    }
    if parse_http_url(&base_url).is_err() {
        return Err("Base URL 必须是完整的 HTTP(S) 地址".to_string());
    }
    if !matches!(provider_type.as_str(), "openai" | "anthropic") {
        return Err(format!(
            "不支持的提供商类型：{provider_type}。目前支持 openai 或 anthropic"
        ));
    }
    Ok(LlmEndpoint {
        provider_type,
        base_url,
        model,
        api_key,
    })
}

pub fn http_client() -> Result<Client, LlmError> {
    Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent("OpenList-Ani/1.0")
        .build()
        .map_err(|_| LlmError::Request)
}

pub async fn complete_text(
    client: &Client,
    endpoint: &LlmEndpoint,
    system: Option<&str>,
    user: &str,
    max_tokens: Option<u32>,
) -> Result<String, LlmError> {
    let (status, body) = send_chat(client, endpoint, system, user, max_tokens).await?;
    if !status.is_success() {
        return Err(LlmError::Request);
    }
    extract_text(&endpoint.provider_type, &body)
}

pub async fn test_connection(endpoint: &LlmEndpoint) -> LlmTestResult {
    let started = Instant::now();
    let client = match http_client() {
        Ok(client) => client,
        Err(_) => {
            return failure_result(endpoint, started, "无法创建 LLM 请求客户端，请稍后重试");
        }
    };
    match send_chat(&client, endpoint, None, TEST_PROMPT, Some(TEST_MAX_TOKENS)).await {
        Ok((status, body)) if status.is_success() => {
            match extract_text(&endpoint.provider_type, &body) {
                Ok(preview) => success_result(endpoint, started, &preview),
                Err(_) => failure_result(
                    endpoint,
                    started,
                    "LLM 已响应，但返回内容无法解析，请检查提供商类型和模型",
                ),
            }
        }
        Ok((status, _)) => failure_result(endpoint, started, &status_error_message(status)),
        Err(error) => failure_result(endpoint, started, &transport_error_message(&error)),
    }
}

pub fn missing_result(message: &str, model: &str, provider_type: &str) -> LlmTestResult {
    LlmTestResult {
        ok: false,
        latency_ms: 0,
        model: model.to_string(),
        provider_type: provider_type.to_string(),
        preview: None,
        message: message.to_string(),
        error: Some(message.to_string()),
    }
}

async fn send_chat(
    client: &Client,
    endpoint: &LlmEndpoint,
    system: Option<&str>,
    user: &str,
    max_tokens: Option<u32>,
) -> Result<(StatusCode, Vec<u8>), LlmError> {
    let base = endpoint.base_url.trim_end_matches('/');
    let request = match endpoint.provider_type.as_str() {
        "openai" => {
            let mut payload = json!({
                "model": endpoint.model,
                "messages": openai_messages(system, user),
            });
            if let Some(max_tokens) = max_tokens {
                payload["max_tokens"] = json!(max_tokens);
            }
            client
                .post(parse_http_url(&format!("{base}/chat/completions"))?)
                .bearer_auth(&endpoint.api_key)
                .json(&payload)
        }
        "anthropic" => {
            let mut payload = json!({
                "model": endpoint.model,
                "max_tokens": max_tokens.unwrap_or(2048),
                "messages": [{"role": "user", "content": user}],
            });
            if let Some(system) = system {
                payload["system"] = json!(system);
            }
            client
                .post(parse_http_url(&format!("{base}/messages"))?)
                .header("x-api-key", &endpoint.api_key)
                .header("anthropic-version", "2023-06-01")
                .json(&payload)
        }
        _ => return Err(LlmError::UnsupportedProvider),
    };

    let mut response = request.send().await.map_err(map_request_error)?;
    let status = response.status();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(map_request_error)? {
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(LlmError::InvalidResponse);
        }
        body.extend_from_slice(&chunk);
    }
    Ok((status, body))
}

fn openai_messages(system: Option<&str>, user: &str) -> Vec<Value> {
    let mut messages = Vec::new();
    if let Some(system) = system {
        messages.push(json!({"role": "system", "content": system}));
    }
    messages.push(json!({"role": "user", "content": user}));
    messages
}

fn extract_text(provider_type: &str, body: &[u8]) -> Result<String, LlmError> {
    let response: Value = serde_json::from_slice(body).map_err(|_| LlmError::InvalidResponse)?;
    let content = if provider_type == "anthropic" {
        response
            .get("content")
            .and_then(Value::as_array)
            .and_then(|blocks| {
                blocks
                    .iter()
                    .find(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            })
            .and_then(|block| block.get("text"))
            .and_then(Value::as_str)
    } else {
        response
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
    }
    .ok_or(LlmError::InvalidResponse)?
    .trim();
    if content.is_empty() {
        return Err(LlmError::InvalidResponse);
    }
    Ok(content.to_string())
}

fn parse_http_url(value: &str) -> Result<Url, LlmError> {
    let url = Url::parse(value.trim()).map_err(|_| LlmError::InvalidUrl)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(LlmError::InvalidUrl);
    }
    Ok(url)
}

fn first_non_empty(override_value: Option<&str>, saved: &str) -> String {
    override_value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| saved.trim())
        .to_string()
}

fn map_request_error(error: reqwest::Error) -> LlmError {
    if error.is_timeout() {
        LlmError::Timeout
    } else if error.is_connect() || error.is_request() {
        LlmError::Network
    } else {
        LlmError::Request
    }
}

fn transport_error_message(error: &LlmError) -> String {
    match error {
        LlmError::InvalidUrl => "Base URL 必须是完整的 HTTP(S) 地址".to_string(),
        LlmError::UnsupportedProvider => {
            "不支持的提供商类型。目前支持 openai 或 anthropic".to_string()
        }
        LlmError::InvalidResponse => {
            "LLM 返回了无法解析的响应，请检查 Base URL 和提供商类型".to_string()
        }
        LlmError::Timeout => "连接超时，请检查 Base URL 与网络".to_string(),
        LlmError::Network => "无法连接 LLM 服务，请检查 Base URL 与网络".to_string(),
        LlmError::Request => "LLM 请求失败，请检查配置后重试".to_string(),
    }
}

fn status_error_message(status: StatusCode) -> String {
    match status.as_u16() {
        400 => "请求被拒绝（HTTP 400），请检查模型名称和提供商类型".to_string(),
        401 | 403 => format!(
            "认证失败（HTTP {}），请检查 API Key 是否正确",
            status.as_u16()
        ),
        404 => "接口不存在（HTTP 404），请检查 Base URL、路径和模型名称".to_string(),
        408 => "连接超时（HTTP 408），请检查 Base URL 与网络".to_string(),
        429 => "请求过于频繁（HTTP 429），请稍后重试".to_string(),
        code if (500..600).contains(&code) => {
            format!("服务端错误（HTTP {code}），请稍后重试或检查 LLM 服务状态")
        }
        code => format!("连接失败（HTTP {code}），请检查 LLM 配置"),
    }
}

fn success_result(endpoint: &LlmEndpoint, started: Instant, preview: &str) -> LlmTestResult {
    let latency_ms = elapsed_ms(started);
    let preview = redact(&truncate(preview, PREVIEW_LIMIT), &endpoint.api_key);
    LlmTestResult {
        ok: true,
        latency_ms,
        model: endpoint.model.clone(),
        provider_type: endpoint.provider_type.clone(),
        preview: Some(preview.clone()),
        message: format!("连接成功（{latency_ms} ms）：{preview}"),
        error: None,
    }
}

fn failure_result(endpoint: &LlmEndpoint, started: Instant, message: &str) -> LlmTestResult {
    let message = redact(message, &endpoint.api_key);
    LlmTestResult {
        ok: false,
        latency_ms: elapsed_ms(started),
        model: endpoint.model.clone(),
        provider_type: endpoint.provider_type.clone(),
        preview: None,
        message: message.clone(),
        error: Some(message),
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn truncate(value: &str, limit: usize) -> String {
    let mut chars = value.chars();
    let preview: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}

fn redact(value: &str, secret: &str) -> String {
    if secret.is_empty() {
        value.to_string()
    } else {
        value.replace(secret, "[redacted]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved() -> LlmEndpoint {
        LlmEndpoint {
            provider_type: "openai".into(),
            base_url: "https://saved.example/v1".into(),
            model: "saved-model".into(),
            api_key: "saved-secret-key".into(),
        }
    }

    #[test]
    fn form_overrides_replace_saved_values_without_requiring_a_new_key() {
        let resolved = resolve_endpoint(
            &saved(),
            &LlmOverrides {
                provider_type: Some(" anthropic ".into()),
                base_url: Some(" https://form.example/v1 ".into()),
                model: Some(" form-model ".into()),
                api_key: Some(" form-secret-key ".into()),
            },
        )
        .unwrap();
        assert_eq!(resolved.provider_type, "anthropic");
        assert_eq!(resolved.base_url, "https://form.example/v1");
        assert_eq!(resolved.model, "form-model");
        assert_eq!(resolved.api_key, "form-secret-key");
    }

    #[test]
    fn blank_api_key_falls_back_to_saved_secret() {
        let resolved = resolve_endpoint(
            &saved(),
            &LlmOverrides {
                api_key: Some("   ".into()),
                model: Some("form-model".into()),
                ..LlmOverrides::default()
            },
        )
        .unwrap();
        assert_eq!(resolved.api_key, "saved-secret-key");
        assert_eq!(resolved.model, "form-model");
        assert_eq!(resolved.base_url, "https://saved.example/v1");
    }

    #[test]
    fn missing_required_fields_return_chinese_errors() {
        let empty = LlmEndpoint {
            provider_type: "openai".into(),
            base_url: String::new(),
            model: String::new(),
            api_key: String::new(),
        };
        assert_eq!(
            resolve_endpoint(&empty, &LlmOverrides::default()).unwrap_err(),
            "请填写 LLM Base URL"
        );
        assert_eq!(
            resolve_endpoint(
                &LlmEndpoint {
                    base_url: "https://example.test/v1".into(),
                    ..empty.clone()
                },
                &LlmOverrides::default()
            )
            .unwrap_err(),
            "请填写 LLM 模型名称"
        );
        assert_eq!(
            resolve_endpoint(
                &LlmEndpoint {
                    base_url: "https://example.test/v1".into(),
                    model: "demo".into(),
                    ..empty
                },
                &LlmOverrides {
                    api_key: Some(" ".into()),
                    ..LlmOverrides::default()
                }
            )
            .unwrap_err(),
            "请填写 API Key，或先保存已配置的密钥后再测试"
        );
    }

    #[test]
    fn redaction_removes_plaintext_keys_from_messages() {
        assert_eq!(
            redact("token saved-secret-key leaked", "saved-secret-key"),
            "token [redacted] leaked"
        );
    }
}
