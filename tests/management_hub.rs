//! CLIProxyAPI hub requests use client keys and can only read the selected account's quota.

mod common;

use std::net::SocketAddr;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicI64, Ordering},
};

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::{Duration, Utc};
use proxi::auth::{Credentials, Secret, Store};
use proxi::providers::{AnthropicOAuth, GeminiApi, OpenAiOAuth, Registry};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};

const AUTH_FILES: &str = "/v0/management/auth-files";
const API_CALL: &str = "/v0/management/api-call";
const CLAUDE: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX: &str = "https://chatgpt.com/backend-api/wham/usage";
const CREDITS: &str = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";

#[derive(Clone)]
struct Upstream {
    calls: Arc<Mutex<Vec<(String, HeaderMap)>>>,
    fail: Arc<AtomicBool>,
    banked: Arc<AtomicI64>,
}

fn claude_usage() -> Value {
    json!({
        "five_hour":{"utilization":23.5,"resets_at":"2030-01-01T05:00:00Z"},
        "seven_day":{"utilization":61,"resets_at":"2030-01-07T00:00:00Z"},
        "limits":[{"kind":"weekly_scoped","percent":95,"resets_at":"2030-01-07T00:00:00Z","scope":{"model":{"display_name":"Opus"}}}]
    })
}

fn codex_usage(banked: i64) -> Value {
    let mut value = json!({"plan_type":"pro","rate_limit":{
        "primary_window":{"used_percent":12,"limit_window_seconds":18000,"reset_at":1893459600i64},
        "secondary_window":{"used_percent":47,"limit_window_seconds":604800,"reset_at":1893978000i64}
    }});
    if banked >= 0 {
        value["rate_limit_reset_credits"] = json!({"available_count":banked});
    }
    value
}

fn credits() -> Value {
    json!({"credits":[{"id":"credit-1","status":"available","reset_type":"codex_rate_limits","expires_at":"2030-01-02T00:00:00Z"}]})
}

async fn vendor(State(state): State<Upstream>, uri: Uri, headers: HeaderMap) -> Response {
    state.calls.lock().unwrap().push((uri.to_string(), headers));
    if state.fail.load(Ordering::SeqCst) {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":{"message":"private-vendor-error-secret"}})))
            .into_response();
    }
    let value = match uri.path() {
        "/api/oauth/usage" => claude_usage(),
        "/backend-api/wham/usage" => codex_usage(state.banked.load(Ordering::SeqCst)),
        _ => credits(),
    };
    Json(value).into_response()
}

struct Fixture {
    gateway: Arc<Gateway>,
    home: tempfile::TempDir,
    _server: common::Server,
    state: Upstream,
}

impl Fixture {
    async fn new(keys: bool) -> Self {
        let state =
            Upstream { calls: Default::default(), fail: Default::default(), banked: Arc::new(AtomicI64::new(1)) };
        let router = Router::new()
            .route("/api/oauth/usage", get(vendor))
            .route("/backend-api/wham/usage", get(vendor))
            .route("/backend-api/wham/rate-limit-reset-credits", get(vendor))
            .with_state(state.clone());
        let server = common::serve(router).await;
        let home = tempfile::tempdir().unwrap();
        let store = Store::new(home.path().join("auth"));
        for (provider, id) in [
            ("anthropic-oauth", "claude"),
            ("openai-oauth", "codex"),
            ("anthropic-oauth", "disabled"),
            ("gemini-api", "gemini"),
        ] {
            let credentials = Credentials {
                access_token: Secret::new(format!("private-{id}-token")),
                refresh_token: Some(Secret::new(format!("private-{id}-refresh"))),
                expires_at: Some(Utc::now() + Duration::days(60)),
                email: Some(format!("{id}@example.test")),
                account_id: Some(format!("workspace-{id}")),
                ..Default::default()
            };
            store.insert(provider, credentials, Some(id)).unwrap();
        }
        let mut registry = Registry::default();
        registry
            .register(Arc::new(AnthropicOAuth::with_endpoints(&server.url, format!("{}/token", server.url))))
            .unwrap();
        registry
            .register(Arc::new(OpenAiOAuth::with_endpoints(
                format!("{}/backend-api/codex", server.url),
                format!("{}/token", server.url),
            )))
            .unwrap();
        registry.register(Arc::new(GeminiApi::default())).unwrap();
        let path = home.path().join("config.toml");
        let mut config = "[accounts.disabled]\ndisabled = true\n".to_owned();
        if keys {
            config.push_str("[clients.keys]\nt3 = \"hub-key\"\n");
        }
        std::fs::write(&path, config).unwrap();
        let settings = Settings {
            config: proxi::config::Config::load(&path).unwrap(),
            config_path: Some(path),
            ..Default::default()
        };
        let gateway = Gateway::load(registry, store, settings).unwrap();
        Self { gateway, home, _server: server, state }
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        key: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut request = Request::builder().method(method).uri(path).header("host", "127.0.0.1:7769");
        if let Some(key) = key {
            request = request.header("authorization", format!("Bearer {key}"));
        }
        let mut request = if let Some(body) = body {
            request.header("content-type", "application/json").body(Body::from(body.to_string())).unwrap()
        } else {
            request.body(Body::empty()).unwrap()
        };
        request.extensions_mut().insert(ConnectInfo("192.0.2.10:1000".parse::<SocketAddr>().unwrap()));
        let (status, headers, text) = common::send(&self.gateway, request).await;
        let value = serde_json::from_str(&text).unwrap_or_else(|_| json!(text));
        (status, headers, value)
    }

    async fn call(&self, account: &str, url: &str) -> (StatusCode, HeaderMap, Value) {
        self.request(Method::POST, API_CALL, Some("hub-key"), Some(api_call(account, url))).await
    }
}

fn api_call(account: &str, url: &str) -> Value {
    json!({"auth_index":account,"method":"GET","url":url,"header":{
        "Authorization":"Bearer $TOKEN$", "User-Agent":"t3-client", "Chatgpt-Account-Id":"caller-override", "Host":"evil.example"
    }})
}

fn body(value: &Value) -> Value {
    serde_json::from_str(value["body"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn hub_always_requires_a_configured_bearer_and_cannot_unlock_the_dashboard() {
    for keys in [false, true] {
        let fixture = Fixture::new(keys).await;
        for path in [AUTH_FILES, API_CALL] {
            let method = if path == AUTH_FILES { Method::GET } else { Method::POST };
            for key in [None, Some("wrong-key"), (!keys).then_some("hub-key")] {
                let (status, headers, _) =
                    fixture.request(method.clone(), path, key, Some(api_call("codex", CODEX))).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED);
                assert_eq!(headers["cache-control"], "no-store");
                assert_eq!(headers["www-authenticate"], "Bearer");
            }
        }
        let request = Request::get(AUTH_FILES).header("x-api-key", "hub-key").body(Body::empty()).unwrap();
        assert_eq!(common::send(&fixture.gateway, request).await.0, StatusCode::UNAUTHORIZED);
        assert!(fixture.state.calls.lock().unwrap().is_empty());
    }
    let fixture = Fixture::new(true).await;
    let mut request = Request::get("/admin/config")
        .header("host", "127.0.0.1:7769")
        .header("authorization", "Bearer hub-key")
        .body(Body::empty())
        .unwrap();
    request.extensions_mut().insert(ConnectInfo("127.0.0.1:1000".parse::<SocketAddr>().unwrap()));
    assert_eq!(common::send(&fixture.gateway, request).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn account_list_has_stable_safe_identity_without_refreshing_or_reading_upstreams() {
    let fixture = Fixture::new(true).await;
    let (status, headers, value) = fixture.request(Method::GET, AUTH_FILES, Some("hub-key"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(value["files"].as_array().unwrap().len(), 3);
    let codex = value["files"].as_array().unwrap().iter().find(|file| file["provider"] == "codex").unwrap();
    assert_eq!(codex["id"], "codex");
    assert_eq!(codex["auth_index"], "codex");
    assert_eq!(codex["email"], "codex@example.test");
    assert_eq!(codex["id_token"], json!({"chatgpt_account_id":"workspace-codex"}));
    assert!(value["files"].as_array().unwrap().iter().any(|file| file["id"] == "disabled" && file["disabled"] == true));
    let text = value.to_string();
    for secret in ["private-", "refresh_token", "access_token", "gemini"] {
        assert!(!text.contains(secret), "{text}");
    }
    assert_eq!(fixture.request(Method::GET, AUTH_FILES, Some("hub-key"), None).await.2, value);
    assert!(fixture.state.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn t3_calls_keep_vendor_shapes_and_share_one_snapshot_per_account() {
    let fixture = Fixture::new(true).await;
    let calls = futures_util::future::join_all((0..6).map(|_| fixture.call("claude", CLAUDE))).await;
    for (status, headers, value) in calls {
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(value["status_code"], 200);
        assert_eq!(body(&value), claude_usage());
    }
    for (url, expected) in [(CREDITS, credits()), (CODEX, codex_usage(1))] {
        let (status, _, value) = fixture.call("codex", url).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["status_code"], 200);
        assert_eq!(body(&value), expected);
    }
    let calls = fixture.state.calls.lock().unwrap();
    assert_eq!(calls.len(), 4, "{calls:?}");
    for (path, headers) in calls.iter() {
        assert_ne!(headers["host"], "evil.example");
        assert_ne!(headers["user-agent"], "t3-client");
        assert_eq!(
            headers["authorization"],
            if path.starts_with("/api/") { "Bearer private-claude-token" } else { "Bearer private-codex-token" }
        );
        if path.starts_with("/backend-api/") {
            assert_eq!(headers["chatgpt-account-id"], "workspace-codex");
        }
    }
    assert_eq!(fixture.gateway.usage("claude").unwrap().windows.len(), 2);
}

#[tokio::test]
async fn unsupported_methods_urls_accounts_and_proxy_overrides_never_reach_an_upstream() {
    let fixture = Fixture::new(true).await;
    let mut denied = Vec::new();
    for url in [
        "http://127.0.0.1:1/",
        "https://evil.example/api/oauth/usage",
        "https://api.anthropic.com.evil.example/api/oauth/usage",
        "https://api.anthropic.com/api/oauth/usage?cedar_ember=1",
        "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume",
    ] {
        denied.push(api_call("claude", url));
    }
    for method in ["POST", "DELETE", "PATCH"] {
        let mut request = api_call("codex", CODEX);
        request["method"] = method.into();
        denied.push(request);
    }
    let mut request = api_call("codex", CODEX);
    request["data"] = "{}".into();
    denied.push(request);
    let mut request = api_call("codex", CODEX);
    request["proxy_url"] = "http://evil.example".into();
    denied.push(request);
    denied.extend([
        api_call("missing", CODEX),
        api_call("claude", CODEX),
        api_call("codex", CLAUDE),
        api_call("gemini", CODEX),
        api_call("disabled", CLAUDE),
    ]);
    for request in denied {
        let (status, _, value) = fixture.request(Method::POST, API_CALL, Some("hub-key"), Some(request.clone())).await;
        assert!(status == StatusCode::BAD_REQUEST || status == StatusCode::FORBIDDEN, "{request}: {status} {value}");
    }
    assert!(fixture.state.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_refresh_does_not_return_old_quota_or_repeat_on_every_hub_request() {
    let fixture = Fixture::new(true).await;
    assert_eq!(fixture.call("codex", CODEX).await.2["status_code"], 200);
    let old_windows = fixture.gateway.usage("codex").unwrap().windows;
    fixture.state.fail.store(true, Ordering::SeqCst);
    fixture.gateway.read_usage(std::time::Duration::ZERO).await;
    let before = fixture.state.calls.lock().unwrap().len();
    for _ in 0..3 {
        let (status, _, value) = fixture.call("codex", CODEX).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(value["status_code"], 503);
        assert!(!value.to_string().contains("private-vendor-error-secret"));
        assert!(body(&value).get("rate_limit").is_none());
    }
    assert_eq!(fixture.state.calls.lock().unwrap().len(), before);
    assert_eq!(fixture.gateway.usage("codex").unwrap().windows, old_windows);
}

#[tokio::test]
async fn zero_credits_are_empty_and_unknown_credits_are_unavailable() {
    for (banked, expected) in [(0, 200), (-1, 503)] {
        let fixture = Fixture::new(true).await;
        fixture.state.banked.store(banked, Ordering::SeqCst);
        let (_, _, value) = fixture.call("codex", CREDITS).await;
        assert_eq!(value["status_code"], expected);
        if banked == 0 {
            assert_eq!(body(&value), json!({"credits":[]}));
        }
        assert_eq!(fixture.state.calls.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn changed_keys_disabled_accounts_and_removed_accounts_take_effect_on_the_next_request() {
    let fixture = Fixture::new(true).await;
    assert_eq!(fixture.call("codex", CODEX).await.2["status_code"], 200);
    std::fs::write(
        fixture.home.path().join("config.toml"),
        "[clients.keys]\nt3 = \"replacement-key\"\n[accounts.codex]\ndisabled = true\n",
    )
    .unwrap();
    fixture.gateway.reload_config();
    assert_eq!(fixture.call("codex", CODEX).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        fixture.request(Method::POST, API_CALL, Some("replacement-key"), Some(api_call("codex", CODEX))).await.0,
        StatusCode::FORBIDDEN
    );
    Store::new(fixture.home.path().join("auth")).remove("codex").unwrap();
    fixture.gateway.reload().await.unwrap();
    assert_eq!(
        fixture.request(Method::POST, API_CALL, Some("replacement-key"), Some(api_call("codex", CODEX))).await.0,
        StatusCode::BAD_REQUEST
    );
    assert!(fixture.gateway.usage("codex").is_none());
}
