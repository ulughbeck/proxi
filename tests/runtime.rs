use proxi::Settings;
use proxi::auth::Store;
use proxi::providers::Registry;
use proxi::runtime::Server;

#[tokio::test]
async fn an_embedded_server_serves_and_stops_without_process_signals() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(
        Registry::default(),
        Store::new(dir.path().join("auth")),
        Settings::default(),
        "127.0.0.1:0".parse().unwrap(),
    )
    .await
    .unwrap();
    let address = server.address().unwrap();
    let weak = std::sync::Arc::downgrade(server.gateway());
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(server.serve(async {
        let _ = stopped.await;
    }));
    let response =
        proxi::gateway::http_client().unwrap().get(format!("http://{address}/healthz")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    drop(response);
    stop.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), task).await.unwrap().unwrap().unwrap();
    assert!(weak.upgrade().is_none());
    let listener = tokio::net::TcpListener::bind(address).await.unwrap();
    drop(listener);
    assert!(!dir.path().join("config.toml").exists());
}

#[tokio::test]
async fn stopping_upkeep_releases_the_gateway_and_prevents_later_reloads() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    let gateway = proxi::Gateway::load(Registry::builtins(), store.clone(), Settings::default()).unwrap();
    let background = gateway.start_upkeep();
    background.shutdown().await;
    store.insert("openai-api", proxi::auth::Credentials::api_key("sk-local-test").unwrap(), Some("new")).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    assert_eq!(gateway.account_count(), 0);
    let weak = std::sync::Arc::downgrade(&gateway);
    drop(gateway);
    assert!(weak.upgrade().is_none());
}

#[tokio::test]
async fn shutdown_waits_for_rotated_credentials_to_be_saved() {
    use axum::{Json, Router, routing::post};
    use proxi::auth::{Credentials, Secret};
    use proxi::providers::OpenAiOAuth;
    use serde_json::json;
    use std::sync::Arc;
    use tokio::sync::Notify;

    let started = Arc::new(Notify::new());
    let released = Arc::new(Notify::new());
    let endpoint_started = started.clone();
    let endpoint_released = released.clone();
    let app = Router::new().route(
        "/token",
        post(move || {
            let started = endpoint_started.clone();
            let released = endpoint_released.clone();
            async move {
                started.notify_one();
                released.notified().await;
                Json(json!({"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    store
        .insert(
            "openai-oauth",
            Credentials {
                access_token: Secret::new("old-access"),
                refresh_token: Some(Secret::new("old-refresh")),
                expires_at: Some(chrono::Utc::now()),
                account_id: Some("account".into()),
                ..Credentials::default()
            },
            Some("rotating"),
        )
        .unwrap();
    let mut registry = Registry::default();
    registry
        .register(Arc::new(OpenAiOAuth::with_endpoints(format!("http://{address}"), format!("http://{address}/token"))))
        .unwrap();
    let gateway = proxi::Gateway::load(registry, store.clone(), Settings::default()).unwrap();
    let background = gateway.start_upkeep();
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified()).await.unwrap();
    let mut stopped = tokio::spawn(background.shutdown());
    assert!(tokio::time::timeout(std::time::Duration::from_millis(20), &mut stopped).await.is_err());
    released.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), stopped).await.unwrap().unwrap();
    let record = store.read("rotating").unwrap();
    assert_eq!(record.credentials.access_token.expose(), "new-access");
    assert_eq!(record.credentials.refresh_token.unwrap().expose(), "new-refresh");
    upstream.abort();
    let _ = upstream.await;
}

#[tokio::test]
async fn startup_readings_do_not_hold_up_the_listener() {
    use axum::{Router, routing::get};
    use proxi::auth::Credentials;
    use proxi::providers::GeminiApi;

    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_url = format!("http://{}", upstream.local_addr().unwrap());
    // The model list never answers.
    let app = Router::new().route("/v1beta/models", get(std::future::pending::<&'static str>));
    tokio::spawn(async move { axum::serve(upstream, app).await });

    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    store.insert("gemini-api", Credentials::api_key("key-one").unwrap(), Some("one")).unwrap();
    let mut registry = Registry::default();
    registry.register(std::sync::Arc::new(GeminiApi::with_endpoint(format!("{upstream_url}/v1beta")))).unwrap();

    let server = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        Server::start(registry, store, Settings::default(), "127.0.0.1:0".parse().unwrap()),
    )
    .await
    .expect("start waited for the upstream")
    .unwrap();
    let address = server.address().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(server.serve(async {
        let _ = stopped.await;
    }));
    let response =
        proxi::gateway::http_client().unwrap().get(format!("http://{address}/healthz")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    drop(response);
    stop.send(()).unwrap();
    // The stalled reading must not delay shutdown.
    tokio::time::timeout(std::time::Duration::from_secs(3), task).await.unwrap().unwrap().unwrap();
}
