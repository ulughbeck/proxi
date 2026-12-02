use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use axum::extract::State;
use axum::routing::post;
use axum::{Form, Json, Router};
use proxi::auth::Store;
use proxi::config::Config;
use proxi::providers::{OpenAiOAuth, Registry};
use proxi::runtime::Server;
use proxi::{Gateway, Settings};
use serde_json::{Value, json};

mod common;

#[derive(Clone, Default)]
struct TokenRequests(Arc<tokio::sync::Mutex<Vec<std::collections::BTreeMap<String, String>>>>);

async fn exchange_token(
    State(requests): State<TokenRequests>,
    Form(form): Form<std::collections::BTreeMap<String, String>>,
) -> Json<Value> {
    requests.0.lock().await.push(form);
    Json(json!({
        "access_token":"management-access-secret",
        "refresh_token":"management-refresh-secret",
        "expires_in":3600,
        "account_id":"management-account-id"
    }))
}

async fn server(
    home: &Path,
) -> (SocketAddr, tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<std::io::Result<()>>) {
    let config_path = home.join("config.toml");
    std::fs::write(
        &config_path,
        "[dashboard]\npassword = \"test-dashboard-password\"\n[server]\nlisten = \"127.0.0.1:0\"\n",
    )
    .unwrap();
    let settings =
        Settings { config: Config::load(&config_path).unwrap(), config_path: Some(config_path), ..Settings::default() };
    let server = Server::start(
        Registry::builtins(),
        Store::new(home.join("accounts")),
        settings,
        "127.0.0.1:0".parse().unwrap(),
    )
    .await
    .unwrap();
    let address = server.address().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(server.serve(async {
        let _ = stopped.await;
    }));
    (address, stop, task)
}

async fn token(client: &wreq::Client, address: SocketAddr) -> String {
    let login = client
        .post(format!("http://{address}/admin/session"))
        .header("sec-fetch-site", "same-origin")
        .json(&json!({"password":"test-dashboard-password"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200);
    let cookie = login.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    let response = client
        .get(format!("http://{address}/admin/bootstrap"))
        .header("cookie", &cookie)
        .header("sec-fetch-site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    format!("{}|{cookie}", response.json::<Value>().await.unwrap()["token"].as_str().unwrap())
}

fn admin(request: wreq::RequestBuilder, token: &str) -> wreq::RequestBuilder {
    let (token, cookie) = token.split_once('|').unwrap();
    request.header("x-proxi-admin", token).header("cookie", cookie).header("sec-fetch-site", "same-origin")
}

#[tokio::test]
async fn api_key_add_remove_updates_store_and_config_without_returning_key() {
    let home = tempfile::tempdir().unwrap();
    let (address, stop, task) = server(home.path()).await;
    let client = proxi::gateway::http_client().unwrap();
    let token = token(&client, address).await;

    let providers = admin(client.get(format!("http://{address}/admin/providers")), &token).send().await.unwrap();
    assert_eq!(providers.status(), 200);
    let providers: Value = providers.json().await.unwrap();
    let rows = providers["providers"].as_array().unwrap();
    assert_eq!(rows.len(), 8);
    assert!(rows.iter().any(|row| row["id"] == "gemini-api" && row["kind"] == "api-key"));
    assert!(rows.iter().any(|row| row["id"] == "gemini-oauth" && row["oauth"] == true));
    assert_eq!(providers["accounts"], json!([]));
    assert!(!home.path().join(".codex/auth.json").exists());

    let response = admin(client.post(format!("http://{address}/admin/accounts")), &token)
        .json(&json!({"provider":"openai-api","name":"dashboard-test","key":"sk-local-test-secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(!body.contains("sk-local-test-secret"));
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["account"]["id"], "dashboard-test");

    let accounts = admin(client.get(format!("http://{address}/admin/providers")), &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(accounts["accounts"][0]["provider"], "openai-api");
    assert!(accounts["accounts"][0].get("shared_with").is_some());

    let response =
        admin(client.delete(format!("http://{address}/admin/accounts/dashboard-test")), &token).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert!(!home.path().join("accounts/dashboard-test.json").exists());

    let response = admin(client.post(format!("http://{address}/admin/accounts")), &token)
        .json(&json!({"provider":"gemini-api","name":"gemini-key","key":"fake-google-secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(!text.contains("fake-google-secret"));
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["account"]["provider"], "gemini-api");
    let response = admin(client.post(format!("http://{address}/admin/logins")), &token)
        .json(&json!({"provider":"gemini-oauth","method":"manual"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let login: Value = response.json().await.unwrap();
    let url = url::Url::parse(login["url"].as_str().unwrap()).unwrap();
    assert_eq!(url.host_str(), Some("accounts.google.com"));
    assert!(url.query_pairs().any(|(key, value)| key == "access_type" && value == "offline"));
    let response =
        admin(client.delete(format!("http://{address}/admin/logins/{}", login["id"].as_str().unwrap())), &token)
            .send()
            .await
            .unwrap();
    assert_eq!(response.status(), 200);
    let response =
        admin(client.delete(format!("http://{address}/admin/accounts/gemini-key")), &token).send().await.unwrap();
    assert_eq!(response.status(), 200);

    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn manual_login_status_and_cancel_do_not_expose_verifier() {
    let home = tempfile::tempdir().unwrap();
    let (address, stop, task) = server(home.path()).await;
    let client = proxi::gateway::http_client().unwrap();
    let token = token(&client, address).await;

    let response = admin(client.post(format!("http://{address}/admin/logins")), &token)
        .json(&json!({"provider":"openai-oauth","method":"manual"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let response: Value = response.json().await.unwrap();
    assert_eq!(response["status"], "pending");
    assert!(response["url"].as_str().unwrap().contains("code_challenge="));
    assert!(response.get("verifier").is_none());
    let id = response["id"].as_str().unwrap();

    let status = admin(client.get(format!("http://{address}/admin/logins/{id}")), &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(status["status"], "pending");

    let cancelled = admin(client.delete(format!("http://{address}/admin/logins/{id}")), &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(cancelled["status"], "cancelled");
    assert!(!home.path().join("accounts/openai-oauth.json").exists());

    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn manual_login_exchanges_with_mock_endpoint_and_saves_without_returning_tokens() {
    let home = tempfile::tempdir().unwrap();
    let config_path = home.path().join("config.toml");
    proxi::config::Config::create_default(&config_path).unwrap();
    let mut config = proxi::config::Config::load(&config_path).unwrap();
    config.dashboard.password = Some(proxi::auth::Secret::new("test-dashboard-password"));

    let requests = TokenRequests::default();
    let token_server =
        common::serve(Router::new().route("/token", post(exchange_token)).with_state(requests.clone())).await;
    let provider = Arc::new(OpenAiOAuth::with_endpoints(&token_server.url, format!("{}/token", token_server.url)));
    let mut registry = Registry::default();
    registry.register(provider).unwrap();
    let gateway = Gateway::load(
        registry,
        Store::new(home.path().join("accounts")),
        Settings { config, config_path: Some(config_path), ..Settings::default() },
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        axum::serve(listener, gateway.router().into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
    });
    let client = proxi::gateway::http_client().unwrap();
    let token = token(&client, address).await;

    let started = admin(client.post(format!("http://{address}/admin/logins")), &token)
        .json(&json!({"provider":"openai-oauth", "name":"mock-login", "method":"manual"}))
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), 200);
    let started: Value = started.json().await.unwrap();
    let id = started["id"].as_str().unwrap();
    let authorize = url::Url::parse(started["url"].as_str().unwrap()).unwrap();
    let state = authorize.query_pairs().find(|(key, _)| key == "state").unwrap().1.to_string();
    let redirect = format!("http://localhost:1455/auth/callback?code=mock-authorization-code&state={state}");

    let submitted = admin(client.post(format!("http://{address}/admin/logins/{id}/complete")), &token)
        .json(&json!({"redirect":redirect}))
        .send()
        .await
        .unwrap();
    assert_eq!(submitted.status(), 200);
    let submitted = submitted.text().await.unwrap();
    assert!(!submitted.contains("management-access-secret"));
    assert!(!submitted.contains("management-refresh-secret"));

    let status = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let response =
                admin(client.get(format!("http://{address}/admin/logins/{id}")), &token).send().await.unwrap();
            let value: Value = response.json().await.unwrap();
            if value["status"] == "complete" || value["status"] == "failed" {
                break value;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(status["status"], "complete", "{status}");
    assert_eq!(status["account"]["id"], "mock-login");
    let status = serde_json::to_string(&status).unwrap();
    assert!(!status.contains("management-access-secret"));
    assert!(!status.contains("management-refresh-secret"));

    let account_path = home.path().join("accounts/mock-login.json");
    let saved: Value = serde_json::from_slice(&std::fs::read(account_path).unwrap()).unwrap();
    assert_eq!(saved["credentials"]["access_token"], "management-access-secret");
    assert_eq!(saved["credentials"]["refresh_token"], "management-refresh-secret");
    let requests = requests.0.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["code"], "mock-authorization-code");
    assert!(!requests[0]["code_verifier"].is_empty());
    assert_eq!(requests[0]["redirect_uri"], "http://localhost:1455/auth/callback");

    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn paid_provider_supports_both_browser_sign_in_and_api_keys() {
    use proxi::providers::{Kind, OpenRouter};
    let home = tempfile::tempdir().unwrap();
    let config_path = home.path().join("config.toml");
    Config::create_default(&config_path).unwrap();
    let mut config = Config::load(&config_path).unwrap();
    config.dashboard.password = Some(proxi::auth::Secret::new("test-dashboard-password"));
    let exchanges = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls = exchanges.clone();
    let upstream = common::serve(Router::new().route(
        "/token",
        post(move |Json(body): Json<Value>| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(body["code"], "mock-code");
            assert_eq!(body["code_challenge_method"], "S256");
            assert!(body["code_verifier"].as_str().is_some_and(|value| !value.is_empty()));
            async { Json(json!({"key":"mock-browser-key-secret"})) }
        }),
    ))
    .await;
    let provider = Arc::new(OpenRouter::with_endpoints(&upstream.url, format!("{}/token", upstream.url)));
    let mut registry = Registry::default();
    registry.register(provider.clone()).unwrap();
    let store = Store::new(home.path().join("accounts"));
    let gateway = Gateway::load(
        registry,
        store.clone(),
        Settings { config, config_path: Some(config_path), ..Default::default() },
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        axum::serve(listener, gateway.router().into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
    });
    let client = proxi::gateway::http_client().unwrap();
    let token = token(&client, address).await;
    let providers: Value = admin(client.get(format!("http://{address}/admin/providers")), &token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(providers["providers"][0]["kind"], "api-key");
    assert_eq!(providers["providers"][0]["oauth"], true);
    let started = admin(client.post(format!("http://{address}/admin/logins")), &token)
        .json(&json!({"provider":"openrouter","method":"manual","name":"browser-key"}))
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), 200);
    let started: Value = started.json().await.unwrap();
    let id = started["id"].as_str().unwrap();
    let url = url::Url::parse(started["url"].as_str().unwrap()).unwrap();
    let params = url.query_pairs().into_owned().collect::<std::collections::HashMap<_, _>>();
    assert!(
        params.contains_key("callback_url")
            && !params.contains_key("client_id")
            && !params.contains_key("redirect_uri")
    );
    let bad = admin(client.post(format!("http://{address}/admin/logins/{id}/complete")), &token)
        .json(&json!({"redirect":format!("{}?code=mock-code&state=wrong",params["callback_url"])}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400);
    assert_eq!(exchanges.load(std::sync::atomic::Ordering::SeqCst), 0);
    let saved = admin(client.post(format!("http://{address}/admin/logins/{id}/complete")), &token)
        .json(&json!({"redirect":format!("{}?code=mock-code&state={}",params["callback_url"],params["state"])}))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200);
    assert!(!saved.text().await.unwrap().contains("mock-browser-key-secret"));
    let status = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let value: Value = admin(client.get(format!("http://{address}/admin/logins/{id}")), &token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if value["status"] == "complete" || value["status"] == "failed" {
                break value;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(status["status"], "complete", "{status}");
    let saved = admin(client.post(format!("http://{address}/admin/accounts")), &token)
        .json(&json!({"provider":"openrouter","name":"pasted-key","key":"mock-pasted-key-secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200);
    assert!(!saved.text().await.unwrap().contains("mock-pasted-key-secret"));
    let records = store.list().unwrap();
    assert_eq!(records.len(), 2);
    assert!(records.iter().all(|record| record.provider == "openrouter"));
    assert_eq!(proxi::Provider::kind(provider.as_ref()), Kind::ApiKey);
    let account = store.read("browser-key").unwrap();
    assert!(account.credentials.refresh_token.is_none() && account.credentials.expires_at.is_none());
    assert_eq!(exchanges.load(std::sync::atomic::Ordering::SeqCst), 1);
    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn malformed_request_bodies_get_a_json_error() {
    let home = tempfile::tempdir().unwrap();
    let (address, stop, task) = server(home.path()).await;
    let client = proxi::gateway::http_client().unwrap();
    let token = token(&client, address).await;

    for body in ["{not json", r#"{"provider":7}"#] {
        let response = admin(client.post(format!("http://{address}/admin/accounts")), &token)
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{body}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"], "Invalid request body");
    }

    let _ = stop.send(());
    task.await.unwrap().unwrap();
}
