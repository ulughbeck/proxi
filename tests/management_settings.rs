use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use proxi::auth::{Credentials, Store};
use proxi::config::Config;
use proxi::providers::Registry;
use proxi::{Gateway, Settings};
use serde_json::{Value, json};

mod common;

async fn server(
    home: &Path,
    with_account: bool,
    config_suffix: &str,
) -> (SocketAddr, Arc<Gateway>, tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<std::io::Result<()>>) {
    let config_path = home.join("config.toml");
    Config::create_default(&config_path).unwrap();
    let text = std::fs::read_to_string(&config_path)
        .unwrap()
        .replace("password = \"\"", "password = \"test-dashboard-password\"");
    std::fs::write(&config_path, text).unwrap();
    if !config_suffix.is_empty() {
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&config_path)
            .unwrap()
            .write_all(config_suffix.as_bytes())
            .unwrap();
    }
    let store = Store::new(home.join("accounts"));
    if with_account {
        store.insert("openai-oauth", common::credentials("local-test"), Some("test-account")).unwrap();
        store
            .insert("openai-api", Credentials::api_key("sk-temporary-test-key").unwrap(), Some("api-account"))
            .unwrap();
    }
    let settings =
        Settings { config: Config::load(&config_path).unwrap(), config_path: Some(config_path), ..Settings::default() };
    let gateway = tokio::task::spawn_blocking(move || Gateway::load(Registry::builtins(), store, settings))
        .await
        .unwrap()
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let inspection = Arc::clone(&gateway);
    let task = tokio::spawn(async move {
        axum::serve(listener, gateway.router().into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
    });
    (address, inspection, stop, task)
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
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    format!("{response}|{cookie}")
}

fn admin(request: wreq::RequestBuilder, token: &str) -> wreq::RequestBuilder {
    let (token, cookie) = token.split_once('|').unwrap();
    request.header("x-proxi-admin", token).header("cookie", cookie).header("sec-fetch-site", "same-origin")
}

#[tokio::test]
async fn quota_history_requires_admin_and_only_counts_enabled_subscriptions() {
    let home = tempfile::tempdir().unwrap();
    let (address, _gateway, stop, task) = server(home.path(), true, "\n[accounts.test-account]\nweight = 2.5\n").await;
    let client = proxi::gateway::http_client().unwrap();
    let url = format!("http://{address}/admin/quota/history");
    assert_eq!(client.get(&url).send().await.unwrap().status(), 401);
    let token = token(&client, address).await;
    let response = admin(client.get(format!("{url}?window=session&hours=6")), &token).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let history = response.json::<Value>().await.unwrap();
    assert_eq!(history["available"], false);
    assert_eq!(history["hours"], 6);
    assert_eq!(history["groups"].as_array().unwrap().len(), 1);
    assert_eq!(history["groups"][0]["provider"], "openai-oauth");
    assert_eq!(
        history["groups"][0]["accounts"],
        json!([{"id":"test-account","name":"test@example.invalid","remaining":null,"resets_at":null}])
    );
    assert_eq!(history["groups"][0]["capacity"], 250.0);
    assert_eq!(history["groups"][0]["missing_accounts"], 1);
    assert!(history["groups"][0]["remaining"].is_null());
    assert_eq!(history["groups"][0]["projected"], json!([]));
    assert!(history["earliest"].is_null());
    assert_eq!(history["ended"], json!([]));
    let from = history["generated_at"].as_i64().unwrap() - 30 * 86_400_000;
    let response = admin(client.get(format!("{url}?hours=24&from={from}")), &token).send().await.unwrap();
    assert_eq!(response.json::<Value>().await.unwrap()["from"], from);
    for query in ["window=other", "hours=2", "hours=bad", "from=bad"] {
        let response = admin(client.get(format!("{url}?{query}")), &token).send().await.unwrap();
        assert_eq!(response.status(), 400, "{query}");
    }
    let saved = admin(client.patch(format!("http://{address}/admin/accounts/test-account")), &token)
        .json(&json!({"disabled":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200);
    let history = admin(client.get(url), &token).send().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(history["groups"], json!([]));
    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn config_writes_preserve_client_keys_reject_stale_and_invalid_updates() {
    let home = tempfile::tempdir().unwrap();
    let config_path = home.path().join("config.toml");
    let (address, gateway, stop, task) = server(home.path(), false, "\n[keys]\nwork = \"do-not-return-this\"\n").await;
    let client = proxi::gateway::http_client().unwrap();
    let token = token(&client, address).await;

    let loaded = admin(client.get(format!("http://{address}/admin/config")), &token).send().await.unwrap();
    assert_eq!(loaded.status(), 200);
    let loaded_text = loaded.text().await.unwrap();
    assert!(loaded_text.contains("work"));
    assert!(!loaded_text.contains("do-not-return-this"));
    assert!(!loaded_text.contains("test-dashboard-password"));
    let loaded: Value = serde_json::from_str(&loaded_text).unwrap();
    let before_invalid = std::fs::read(&config_path).unwrap();
    let mut invalid = loaded.clone();
    invalid["unknown"] = json!("value");
    let response =
        admin(client.put(format!("http://{address}/admin/config")), &token).json(&invalid).send().await.unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(std::fs::read(&config_path).unwrap(), before_invalid);
    let revision = loaded["revision"].as_str().unwrap().to_owned();
    let mut update = loaded;
    update["keys"] = json!([{"name":"work", "key":" "}]);
    update["observability"]["capture_content"] = json!(true);
    let saved = admin(client.put(format!("http://{address}/admin/config")), &token).json(&update).send().await.unwrap();
    assert_eq!(saved.status(), 200);
    let saved_text = saved.text().await.unwrap();
    assert!(!saved_text.contains("do-not-return-this"));
    assert!(!saved_text.contains("test-dashboard-password"));
    let saved: Value = serde_json::from_str(&saved_text).unwrap();
    assert_eq!(saved["restart_required"], json!(["observability"]));
    let stored = std::fs::read_to_string(&config_path).unwrap();
    assert!(stored.contains("do-not-return-this"));
    assert!(stored.contains("password = \"test-dashboard-password\""));
    assert_eq!(gateway.config().keys.len(), 1);
    assert!(gateway.config().observability.capture_content);

    let before_stale = std::fs::read(&config_path).unwrap();
    update["revision"] = json!(revision);
    let stale = admin(client.put(format!("http://{address}/admin/config")), &token).json(&update).send().await.unwrap();
    assert_eq!(stale.status(), 409);
    assert_eq!(std::fs::read(&config_path).unwrap(), before_stale);

    let latest = admin(client.get(format!("http://{address}/admin/config")), &token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let mut invalid = latest;
    invalid["observability"]["retention_days"] = json!(0);
    let before_invalid = std::fs::read(&config_path).unwrap();
    let response =
        admin(client.put(format!("http://{address}/admin/config")), &token).json(&invalid).send().await.unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(std::fs::read(&config_path).unwrap(), before_invalid);

    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn routing_writes_update_live_settings_and_refuse_unknown_accounts() {
    let home = tempfile::tempdir().unwrap();
    let (address, gateway, stop, task) = server(home.path(), true, "").await;
    let client = proxi::gateway::http_client().unwrap();
    let token = token(&client, address).await;
    let loaded = admin(client.get(format!("http://{address}/admin/config")), &token).send().await.unwrap();
    assert_eq!(loaded.status(), 200);
    let mut config = loaded.json::<Value>().await.unwrap();
    assert_eq!(config["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(config["accounts"][0]["id"], "test-account");
    assert_eq!(config["banked_resets"]["when_usage_exhausted"], true);
    assert_eq!(config["banked_resets"]["when_reset_expiring"], true);
    config["routing"]["strategy"] = json!("balanced");
    config["banked_resets"]["when_usage_exhausted"] = json!(false);
    config["banked_resets"]["when_reset_expiring"] = json!(true);
    config["accounts"][0]["weight"] = json!(3.0);
    config["accounts"][0]["order"] = json!(1);
    let saved = admin(client.put(format!("http://{address}/admin/config")), &token).json(&config).send().await.unwrap();
    assert_eq!(saved.status(), 200);
    let saved: Value = saved.json().await.unwrap();
    assert_eq!(saved["routing"]["strategy"], "balanced");
    assert_eq!(saved["banked_resets"]["when_usage_exhausted"], false);
    assert_eq!(saved["banked_resets"]["when_reset_expiring"], true);
    assert_eq!(saved["accounts"][0]["weight"], 3.0);
    assert_eq!(gateway.config().routing.strategy, proxi::config::Strategy::Balanced);
    assert!(!gateway.config().banked_resets.when_usage_exhausted);
    assert!(gateway.config().banked_resets.when_reset_expiring);
    assert_eq!(gateway.config().account("test-account").weight, 3.0);

    let mut unknown = saved;
    unknown["accounts"][0]["id"] = json!("not-saved");
    let before = std::fs::read(home.path().join("config.toml")).unwrap();
    let response =
        admin(client.put(format!("http://{address}/admin/config")), &token).json(&unknown).send().await.unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(std::fs::read(home.path().join("config.toml")).unwrap(), before);

    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn provider_switches_update_both_kinds_without_overwriting_other_settings() {
    let home = tempfile::tempdir().unwrap();
    let (address, gateway, stop, task) =
        server(home.path(), true, "\n# preserve provider settings\n[accounts.api-account]\nweight = 7\norder = 2\n")
            .await;
    let client = proxi::gateway::http_client().unwrap();
    let token = token(&client, address).await;
    let get = |path: &str| admin(client.get(format!("http://{address}/admin/{path}")), &token);
    let initial = get("config").send().await.unwrap().json::<Value>().await.unwrap();
    let mut revision = initial["revision"].clone();
    let credentials = std::fs::read(home.path().join("accounts/api-account.json")).unwrap();
    for id in ["test-account", "api-account"] {
        let response = admin(client.patch(format!("http://{address}/admin/accounts/{id}")), &token)
            .json(&json!({"disabled":true}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let response = response.json::<Value>().await.unwrap();
        assert_eq!(response["previous_revision"], revision);
        revision = response["revision"].clone();
        assert_eq!(response["id"], id);
        assert!(gateway.config().account(id).disabled);
    }
    let providers = get("providers").send().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(providers["accounts"].as_array().unwrap().len(), 2);
    assert!(providers["accounts"].as_array().unwrap().iter().all(|account| account["disabled"] == true));
    let quota = get("quota").send().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(
        quota,
        json!({"accounts":[{"id":"test-account","provider":"openai-oauth","email":"test@example.invalid","disabled":true,"usage":null}]})
    );
    let mut config = get("config").send().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(config["accounts"].as_array().unwrap().len(), 1);
    config["accounts"][0]["weight"] = json!(3.0);
    // Settings edits change weight and order, and leave enabled states alone.
    config["accounts"][0]["disabled"] = json!(false);
    let saved = admin(client.put(format!("http://{address}/admin/config")), &token).json(&config).send().await.unwrap();
    assert_eq!(saved.status(), 200);
    assert!(gateway.config().account("test-account").disabled);
    assert!(gateway.config().account("api-account").disabled);
    assert_eq!(gateway.config().account("api-account").weight, 7.0);
    assert_eq!(gateway.config().account("api-account").order, Some(2));
    let text = std::fs::read_to_string(home.path().join("config.toml")).unwrap();
    assert!(text.contains("# preserve provider settings"));
    assert_eq!(std::fs::read(home.path().join("accounts/api-account.json")).unwrap(), credentials);
    let before = text;
    let missing = admin(client.patch(format!("http://{address}/admin/accounts/missing")), &token)
        .json(&json!({"disabled":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    assert_eq!(std::fs::read_to_string(home.path().join("config.toml")).unwrap(), before);
    let enabled = admin(client.patch(format!("http://{address}/admin/accounts/api-account")), &token)
        .json(&json!({"disabled":false}))
        .send()
        .await
        .unwrap();
    assert_eq!(enabled.status(), 200);
    assert!(!gateway.config().account("api-account").disabled);
    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn switching_an_account_changes_the_next_request_without_a_restart() {
    let upstream = common::start(vec![("sk-a", common::chatgpt()), ("sk-b", common::chatgpt())]).await;
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.toml");
    std::fs::write(&path, "[dashboard]\npassword = 'test-dashboard-password'\n[routing]\nstrategy = 'fill-first'\n")
        .unwrap();
    let store = Store::new(home.path().join("accounts"));
    for id in ["a", "b"] {
        store.insert("openai-api", Credentials::api_key(&format!("sk-{id}")).unwrap(), Some(id)).unwrap();
    }
    let gateway = Gateway::load(
        common::registry(&upstream.url),
        store,
        Settings { config: Config::load(&path).unwrap(), config_path: Some(path), ..Default::default() },
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let router = gateway.router();
    let task = tokio::spawn(async move {
        axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
    });
    let client = proxi::gateway::http_client().unwrap();
    let token = token(&client, address).await;
    let body = json!({"model":"gpt-5.4","input":"question"});
    assert_eq!(common::call(&gateway, "/v1/responses", body.clone()).await.0, 200);
    for disabled in [true, false] {
        let response = admin(client.patch(format!("http://{address}/admin/accounts/a")), &token)
            .json(&json!({"disabled":disabled}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(common::call(&gateway, "/v1/responses", body.clone()).await.0, 200);
    }
    assert_eq!(upstream.calls(), ["sk-a", "sk-b", "sk-a"]);
    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
}
