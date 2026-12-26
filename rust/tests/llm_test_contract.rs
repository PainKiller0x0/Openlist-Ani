use std::{
    fs,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, Request, StatusCode},
    response::IntoResponse,
    routing::post,
};
use openlist_ani_rs::{AppState, auth::AuthSettings, router};
use serde_json::{Value, json};
use tempfile::tempdir;
use tower::ServiceExt;

const SAVED_KEY: &str = "saved-llm-secret-key";
const FORM_KEY: &str = "form-llm-secret-key";

#[derive(Clone)]
struct Stub {
    status: StatusCode,
    body: Value,
    delay_ms: u64,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
}

impl Default for Stub {
    fn default() -> Self {
        Self {
            status: StatusCode::OK,
            body: json!({}),
            delay_ms: 0,
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[derive(Clone, Debug)]
struct CapturedRequest {
    path: String,
    authorization: Option<String>,
    api_key_header: Option<String>,
    model: String,
    max_tokens: Option<u64>,
}

async fn capture(
    State(stub): State<Stub>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    if stub.delay_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(stub.delay_ms)).await;
    }
    stub.requests.lock().unwrap().push(CapturedRequest {
        path: uri.path().to_string(),
        authorization: headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
        api_key_header: headers
            .get("x-api-key")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
        model: body["model"].as_str().unwrap_or("").to_string(),
        max_tokens: body["max_tokens"].as_u64(),
    });
    (stub.status, Json(stub.body))
}

async fn llm_stub(stub: Stub) -> (String, Arc<Mutex<Vec<CapturedRequest>>>) {
    let requests = Arc::clone(&stub.requests);
    let app = Router::new()
        .route("/v1/chat/completions", post(capture))
        .route("/alt/chat/completions", post(capture))
        .route("/v1/messages", post(capture))
        .with_state(stub);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, requests)
}

fn write_config(path: &std::path::Path, base_url: &str, api_key: &str, model: &str) {
    fs::write(
        path,
        format!(
            r#"
[llm]
provider_type = "openai"
openai_api_key = "{api_key}"
openai_base_url = "{base_url}"
openai_model = "{model}"
[backend]
host = "127.0.0.1"
port = 19014
"#
        ),
    )
    .unwrap();
}

fn app_with_config(config: &std::path::Path) -> axum::Router {
    let directory = config.parent().unwrap();
    router(
        AppState::new(
            directory.join("unused-data.db"),
            directory.join("unused-tasks.db"),
        )
        .with_config_file(config),
    )
}

async fn post_json(app: axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn openai_ok() -> Value {
    json!({"choices": [{"message": {"content": "OK"}}]})
}

#[tokio::test]
async fn form_overrides_are_used_without_mutating_saved_config() {
    let stub = Stub {
        status: StatusCode::OK,
        body: openai_ok(),
        ..Stub::default()
    };
    let (base, requests) = llm_stub(stub).await;
    let directory = tempdir().unwrap();
    let config = directory.path().join("config.toml");
    write_config(&config, &format!("{base}/v1"), SAVED_KEY, "saved-model");
    let before = fs::read(&config).unwrap();

    let (status, body) = post_json(
        app_with_config(&config),
        "/api/ui/llm/test",
        json!({
            "provider_type": "openai",
            "base_url": format!("{base}/alt"),
            "model": "form-model",
            "api_key": FORM_KEY
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["model"], "form-model");
    assert_eq!(body["provider_type"], "openai");
    assert!(body["latency_ms"].as_u64().is_some());
    assert!(body["message"].as_str().unwrap().contains("连接成功"));
    assert_eq!(fs::read(&config).unwrap(), before);

    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/alt/chat/completions");
    assert_eq!(captured[0].model, "form-model");
    assert_eq!(captured[0].max_tokens, Some(16));
    assert_eq!(
        captured[0].authorization.as_deref(),
        Some("Bearer form-llm-secret-key")
    );
    let encoded = body.to_string();
    assert!(!encoded.contains(FORM_KEY));
    assert!(!encoded.contains(SAVED_KEY));
}

#[tokio::test]
async fn blank_api_key_falls_back_to_saved_secret() {
    let stub = Stub {
        status: StatusCode::OK,
        body: openai_ok(),
        ..Stub::default()
    };
    let (base, requests) = llm_stub(stub).await;
    let directory = tempdir().unwrap();
    let config = directory.path().join("config.toml");
    write_config(&config, &format!("{base}/v1"), SAVED_KEY, "saved-model");

    let (status, body) = post_json(
        app_with_config(&config),
        "/api/ui/llm/test",
        json!({
            "provider_type": "openai",
            "base_url": format!("{base}/v1"),
            "model": "saved-model",
            "api_key": "   "
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    let captured = requests.lock().unwrap();
    assert_eq!(
        captured[0].authorization.as_deref(),
        Some("Bearer saved-llm-secret-key")
    );
    assert!(!body.to_string().contains(SAVED_KEY));
}

#[tokio::test]
async fn missing_required_fields_return_clear_chinese_errors() {
    let directory = tempdir().unwrap();
    let config = directory.path().join("config.toml");
    fs::write(
        &config,
        r#"
[llm]
provider_type = "openai"
openai_api_key = ""
openai_base_url = ""
openai_model = ""
[backend]
host = "127.0.0.1"
port = 19014
"#,
    )
    .unwrap();

    let (status, missing_url) =
        post_json(app_with_config(&config), "/api/ui/llm/test", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(missing_url["ok"], false);
    assert_eq!(missing_url["error"], "请填写 LLM Base URL");

    let (status, missing_model) = post_json(
        app_with_config(&config),
        "/api/ui/llm/test",
        json!({"base_url": "https://example.test/v1"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(missing_model["ok"], false);
    assert_eq!(missing_model["error"], "请填写 LLM 模型名称");

    let (status, missing_key) = post_json(
        app_with_config(&config),
        "/api/ui/llm/test",
        json!({
            "base_url": "https://example.test/v1",
            "model": "demo-model",
            "api_key": " "
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(missing_key["ok"], false);
    assert_eq!(
        missing_key["error"],
        "请填写 API Key，或先保存已配置的密钥后再测试"
    );
}

#[tokio::test]
async fn mock_success_and_http_errors_never_leak_the_api_key() {
    let directory = tempdir().unwrap();
    let config = directory.path().join("config.toml");

    let success = Stub {
        status: StatusCode::OK,
        body: openai_ok(),
        ..Stub::default()
    };
    let (base, _) = llm_stub(success).await;
    write_config(&config, &format!("{base}/v1"), SAVED_KEY, "saved-model");
    let (status, body) = post_json(app_with_config(&config), "/api/ui/llm/test", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["preview"], "OK");
    assert!(body["latency_ms"].as_u64().unwrap() < 30_000);
    assert!(!body.to_string().contains(SAVED_KEY));

    for (code, snippet) in [
        (StatusCode::UNAUTHORIZED, "认证失败（HTTP 401）"),
        (StatusCode::NOT_FOUND, "接口不存在（HTTP 404）"),
        (StatusCode::INTERNAL_SERVER_ERROR, "服务端错误（HTTP 500）"),
    ] {
        let stub = Stub {
            status: code,
            body: json!({"error": {"message": format!("bad key {SAVED_KEY}")}}),
            ..Stub::default()
        };
        let (base, _) = llm_stub(stub).await;
        write_config(&config, &format!("{base}/v1"), SAVED_KEY, "saved-model");
        let (status, body) =
            post_json(app_with_config(&config), "/api/ui/llm/test", json!({})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], false);
        assert!(
            body["error"].as_str().unwrap().contains(snippet),
            "{}",
            body["error"]
        );
        assert!(!body.to_string().contains(SAVED_KEY));
    }

    let invalid = Stub {
        status: StatusCode::OK,
        body: json!({"unexpected": true}),
        ..Stub::default()
    };
    let (base, _) = llm_stub(invalid).await;
    write_config(&config, &format!("{base}/v1"), SAVED_KEY, "saved-model");
    let (status, body) = post_json(app_with_config(&config), "/api/ui/llm/test", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], false);
    assert!(body["error"].as_str().unwrap().contains("返回内容无法解析"));
    assert!(!body.to_string().contains(SAVED_KEY));
}

#[tokio::test]
async fn anthropic_override_uses_messages_endpoint_and_saved_blank_fallback() {
    let stub = Stub {
        status: StatusCode::OK,
        body: json!({"content": [{"type": "text", "text": "OK"}]}),
        ..Stub::default()
    };
    let (base, requests) = llm_stub(stub).await;
    let directory = tempdir().unwrap();
    let config = directory.path().join("config.toml");
    write_config(&config, &format!("{base}/v1"), SAVED_KEY, "saved-model");

    let (status, body) = post_json(
        app_with_config(&config),
        "/api/ui/llm/test",
        json!({
            "llm_provider_type": "anthropic",
            "llm_base_url": format!("{base}/v1"),
            "llm_model": "claude-test",
            "llm_api_key": ""
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["provider_type"], "anthropic");
    let captured = requests.lock().unwrap();
    assert_eq!(captured[0].path, "/v1/messages");
    assert_eq!(captured[0].api_key_header.as_deref(), Some(SAVED_KEY));
    assert_eq!(captured[0].model, "claude-test");
}

#[tokio::test]
async fn unreachable_endpoint_returns_network_error_without_leaking_key() {
    let directory = tempdir().unwrap();
    let config = directory.path().join("config.toml");
    write_config(&config, "http://127.0.0.1:1/v1", SAVED_KEY, "saved-model");
    let (status, body) = post_json(app_with_config(&config), "/api/ui/llm/test", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], false);
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains("无法连接") || error.contains("超时") || error.contains("请求失败"),
        "{error}"
    );
    assert!(!body.to_string().contains(SAVED_KEY));
}

#[tokio::test]
async fn llm_test_requires_login_when_auth_is_configured() {
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/auth.synthetic.json")).unwrap();
    let auth = AuthSettings::new(
        fixture["username"].as_str().unwrap(),
        fixture["passwordHash"].as_str().unwrap(),
        Some(fixture["secret"].as_str().unwrap().to_string()),
    )
    .unwrap();
    let directory = tempdir().unwrap();
    let config = directory.path().join("config.toml");
    write_config(&config, "https://example.test/v1", SAVED_KEY, "saved-model");
    let app = router(
        AppState::new(
            directory.path().join("unused-data.db"),
            directory.path().join("unused-tasks.db"),
        )
        .with_auth(auth)
        .with_config_file(&config),
    );
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ui/llm/test")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
