//! `up`'s upkeep and the model list: settings and accounts reload while slow upstream jobs run, and clients see
//! only models that routing would serve. Accounts and settings edited while serving apply without a restart.

mod common;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use common::{Server, call, chatgpt, start};
use http_body_util::BodyExt;
use proxi::auth::{Credentials, Secret, Store};
use proxi::providers::{OpenAiApi, OpenAiOAuth, Registry};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};
use tower::ServiceExt;

/// Model lists by token, and token and list endpoints that take a minute for `slow` accounts.
async fn server() -> Server {
    let router = Router::new()
        .route(
            "/models",
            get(|headers: HeaderMap| async move {
                match headers["authorization"].to_str().unwrap() {
                    "Bearer slow" => {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        Json(json!({"models":[]}))
                    }
                    "Bearer off" => Json(json!({"models":[{"slug":"gpt-off"}]})),
                    "Bearer sk-key" => Json(json!({"data":[{"id":"gpt-4.1-mini","object":"model"}]})),
                    _ => Json(json!({"models":[{"slug":"gpt-5.4"}]})),
                }
            }),
        )
        .route(
            "/token",
            post(|| async {
                tokio::time::sleep(Duration::from_secs(60)).await;
                Json(json!({"access_token":"new","refresh_token":"rotated","expires_in":3600}))
            }),
        );
    common::serve(router).await
}

fn credentials(token: &str, valid: chrono::Duration) -> Credentials {
    Credentials {
        access_token: Secret::new(token),
        refresh_token: (!token.starts_with("sk-")).then(|| Secret::new("refresh")),
        expires_at: (!token.starts_with("sk-")).then(|| Utc::now() + valid),
        account_id: Some("account".into()),
        project_id: None,
        email: None,
        device_id: None,
        client_id: None,
        account_track: None,
        refreshed_at: None,
        issued: None,
    }
}

fn gateway(server: &Server, store: &Store, path: &std::path::Path) -> Arc<Gateway> {
    let mut registry = Registry::default();
    registry.register(Arc::new(OpenAiOAuth::with_endpoints(&server.url, format!("{}/token", server.url)))).unwrap();
    registry.register(Arc::new(OpenAiApi::with_endpoint(&server.url))).unwrap();
    let config = proxi::config::Config::load(path).unwrap();
    let settings = Settings { config, config_path: Some(path.to_path_buf()), ..Settings::default() };
    Gateway::load(registry, store.clone(), settings).unwrap()
}

/// Waits up to five seconds for `check` to pass.
async fn eventually(check: impl Fn() -> bool) -> bool {
    for _ in 0..50 {
        if check() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test]
async fn settings_and_accounts_reload_while_a_token_renewal_and_a_model_list_hang() {
    let server = server().await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[routing]\nstrategy = \"balanced\"\n").unwrap();
    // This token is inside its renewal lead, and the token endpoint takes a minute.
    store.insert("openai-oauth", credentials("renewing", chrono::Duration::hours(1)), Some("renewing")).unwrap();
    let gateway = gateway(&server, &store, &path);
    let upkeep = gateway.start_upkeep();

    // A new account's model list takes a minute too.
    store.insert("openai-oauth", credentials("slow", chrono::Duration::days(30)), Some("slow")).unwrap();
    assert!(eventually(|| gateway.account_count() == 2).await);
    std::fs::write(&path, "[routing]\nstrategy = \"fill-first\"\n").unwrap();
    assert!(eventually(|| gateway.config().routing.strategy == proxi::config::Strategy::FillFirst).await);
    // These deliberately slow jobs are test fixtures; abort them instead of waiting for their upstreams.
    drop(upkeep);
}

async fn listed(gateway: &Arc<Gateway>) -> Vec<String> {
    let response = gateway.router().oneshot(Request::get("/v1/models").body(Body::empty()).unwrap()).await.unwrap();
    let models: Value = serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    models["data"].as_array().unwrap().iter().map(|model| model["id"].as_str().unwrap().to_string()).collect()
}

#[tokio::test]
async fn the_model_list_leaves_out_accounts_routing_would_not_use() {
    let server = server().await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    let path = dir.path().join("config.toml");
    let month = chrono::Duration::days(30);
    store.insert("openai-oauth", credentials("on", month), Some("on")).unwrap();
    store.insert("openai-oauth", credentials("off", month), Some("off")).unwrap();
    store.insert("openai-api", credentials("sk-key", month), Some("key")).unwrap();
    std::fs::write(&path, "[routing]\napi-keys = \"off\"\n[accounts.off]\ndisabled = true\n").unwrap();
    let gateway = gateway(&server, &store, &path);
    assert!(gateway.refresh_models().await.is_empty());
    assert_eq!(listed(&gateway).await, ["gpt-5.4"]);

    std::fs::write(&path, "[routing]\napi-keys = \"fallback\"\n").unwrap();
    gateway.reload_config();
    assert_eq!(listed(&gateway).await, ["gpt-4.1-mini", "gpt-5.4", "gpt-off"]);
}

#[tokio::test]
async fn accounts_added_or_removed_while_serving_are_used_without_a_restart() {
    let upstream = start(vec![("ready", chatgpt())]).await;
    let (gateway, dir) = common::gateway(&upstream, &[], "");
    let store = common::store(&dir);
    let body = json!({"model":"gpt-5.4","input":"question"});
    let (status, _, _) = call(&gateway, "/v1/responses", body.clone()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    store.insert("openai-oauth", common::credentials("ready"), Some("new")).unwrap();
    std::fs::write(store.directory().join("broken.json"), "{}").unwrap();
    let added = gateway.reload().await.unwrap();
    assert_eq!(added.iter().map(|account| account.id.as_str()).collect::<Vec<_>>(), ["new"]);
    assert!(gateway.reload().await.unwrap().is_empty());
    let (status, _, _) = call(&gateway, "/v1/responses", body.clone()).await;
    assert_eq!(status, StatusCode::OK);
    store.remove("new").unwrap();
    gateway.reload().await.unwrap();
    assert_eq!(gateway.account_count(), 0);
    let (status, _, _) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn a_running_gateway_follows_its_settings_file_and_gives_new_accounts_a_section() {
    let upstream = start(vec![]).await;
    let auth = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.toml");
    std::fs::write(&path, "[routing]\nstrategy = \"balanced\"\n").unwrap();
    let store = Store::new(auth.path());
    let config = proxi::config::Config::load(&path).unwrap();
    let settings = Settings { config, config_path: Some(path.clone()), ..Settings::default() };
    let gateway = Gateway::load(common::registry(&upstream.url), store.clone(), settings).unwrap();
    assert_eq!(gateway.config().routing.strategy, proxi::config::Strategy::Balanced);

    // An edit applies without a restart. A broken edit keeps the settings that work.
    std::fs::write(&path, "[routing]\nstrategy = \"fill-first\"\n").unwrap();
    gateway.reload_config();
    assert_eq!(gateway.config().routing.strategy, proxi::config::Strategy::FillFirst);
    std::fs::write(&path, "[routing]\nstrategy = \"fastest\"\n").unwrap();
    gateway.reload_config();
    assert_eq!(gateway.config().routing.strategy, proxi::config::Strategy::FillFirst);

    // An account signed in while serving gets its section, and the file stays valid.
    std::fs::write(&path, "[routing]\nstrategy = \"fill-first\"\n").unwrap();
    store.insert("openai-oauth", common::credentials("ready"), Some("chatgpt")).unwrap();
    gateway.reload().await.unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("[accounts.chatgpt]"), "{text}");
    assert_eq!(gateway.config().account("chatgpt").weight, 1.0);
}

#[tokio::test]
async fn client_keys_come_from_the_settings_file_and_apply_without_a_restart() {
    let upstream = start(vec![("ready", chatgpt())]).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    store.insert("openai-oauth", common::credentials("ready"), None).unwrap();
    let path = dir.path().join("config.toml");
    let settings = Settings { config_path: Some(path.clone()), ..Settings::default() };
    let gateway = Gateway::load(common::registry(&upstream.url), store, settings).unwrap();
    let send = |peer: &str, key: Option<&str>| {
        let mut request = common::request("/v1/responses");
        if let Some(key) = key {
            request = request.header("x-api-key", key);
        }
        let mut request = request.body(Body::from(json!({"model":"gpt-5.4","input":"question"}).to_string())).unwrap();
        request.extensions_mut().insert(axum::extract::ConnectInfo(peer.parse::<std::net::SocketAddr>().unwrap()));
        let gateway = gateway.clone();
        async move { common::send(&gateway, request).await.0 }
    };
    // Without keys, only this machine is served.
    assert_eq!(send("127.0.0.1:1", None).await, StatusCode::OK);
    assert_eq!(send("192.168.1.20:1", None).await, StatusCode::UNAUTHORIZED);

    std::fs::write(&path, "[keys]\nlaptop = \"laptop-key\"\n").unwrap();
    gateway.reload_config();
    assert_eq!(send("127.0.0.1:1", None).await, StatusCode::UNAUTHORIZED);
    assert_eq!(send("192.168.1.20:1", Some("laptop-key")).await, StatusCode::OK);

    // A file with a repeated key is refused, and the previous keys stay.
    std::fs::write(&path, "[keys]\nlaptop = \"same-key\"\ndesktop = \"same-key\"\n").unwrap();
    assert!(proxi::config::Config::load(&path).is_err());
    gateway.reload_config();
    assert_eq!(send("192.168.1.20:1", Some("laptop-key")).await, StatusCode::OK);

    // A trusted proxy on this machine, such as `tailscale serve`, connects over loopback for remote callers.
    std::fs::write(&path, "[observability]\ntrusted-proxies = [\"127.0.0.1/32\"]\n").unwrap();
    gateway.reload_config();
    let proxied = |forwarded: &'static str| {
        let mut request = common::request("/v1/responses")
            .header("x-forwarded-for", forwarded)
            .body(Body::from(json!({"model":"gpt-5.4","input":"question"}).to_string()))
            .unwrap();
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo("127.0.0.1:1".parse::<std::net::SocketAddr>().unwrap()));
        let gateway = gateway.clone();
        async move { common::send(&gateway, request).await.0 }
    };
    assert_eq!(proxied("100.64.0.7").await, StatusCode::UNAUTHORIZED);
    assert_eq!(proxied("127.0.0.1").await, StatusCode::OK);
    // A proxy that appends to what the client sent, as nginx does, passes its garbage on.
    for garbage in ["garbage, 100.64.0.7", "garbage, 127.0.0.1", "127.0.0.1:80", ""] {
        assert_eq!(proxied(garbage).await, StatusCode::UNAUTHORIZED, "{garbage:?}");
    }
}

#[tokio::test]
async fn an_entry_that_is_not_an_object_is_refused() {
    let upstream = common::start(vec![("token", common::claude())]).await;
    let (gateway, _dir) = common::gateway(&upstream, &[("anthropic-oauth", "token")], "");
    for field in ["messages", "system", "tools"] {
        let mut body = json!({"model":"claude-sonnet-4-6","max_tokens":10,"messages":[{"role":"user","content":"Hi"}]});
        body[field] = json!(["text"]);
        let (status, _, text) = common::call(&gateway, "/v1/messages", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {text}");
        assert!(text.contains(&format!("each {field} entry must be an object")), "{text}");
    }
    assert!(upstream.calls().is_empty());
}
