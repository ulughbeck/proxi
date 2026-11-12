mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use proxi::auth::Store;
use proxi::config::Config;
use proxi::providers::{OpenAiOAuth, Registry};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct Reading {
    phase: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
    writes: Arc<AtomicUsize>,
}

async fn usage(State(reading): State<Reading>) -> Response {
    reading.calls.fetch_add(1, Ordering::SeqCst);
    let phase = reading.phase.load(Ordering::SeqCst);
    if phase == 2 {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    Json(json!({
        "rate_limit": {
            "allowed":true, "limit_reached":false,
            "primary_window":{"used_percent":if phase == 0 {22} else {25},"limit_window_seconds":604800,"reset_after_seconds":86400},
            "secondary_window":{"used_percent":if phase == 0 {1} else {100},"limit_window_seconds":18000,"reset_after_seconds":if phase == 0 {3600} else {-60}}
        }
    })).into_response()
}

#[tokio::test]
async fn dashboard_reports_the_same_remaining_quota_as_doctor_and_hides_expired_windows() {
    let reading = Reading::default();
    let counter = reading.clone();
    let upstream = common::serve(
        Router::new()
            .route("/wham/usage", get(usage))
            .route("/codex/models", get(|| async { Json(json!({"models":[]})) }))
            .fallback(|| async { StatusCode::NOT_FOUND })
            .with_state(reading.clone())
            .layer(middleware::from_fn(move |request: Request, next: Next| {
                let counter = counter.clone();
                async move {
                    if request.method() != axum::http::Method::GET {
                        counter.writes.fetch_add(1, Ordering::SeqCst);
                    }
                    next.run(request).await
                }
            })),
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let config_path = home.path().join("config.toml");
    Config::create_default(&config_path).unwrap();
    let text = std::fs::read_to_string(&config_path)
        .unwrap()
        .replace("dashboard-password = \"\"", "dashboard-password = \"test-dashboard-password\"");
    std::fs::write(&config_path, text).unwrap();
    let store = Store::new(home.path().join("auth"));
    store.insert("openai-oauth", common::credentials("local-usage-token"), Some("account")).unwrap();
    let mut registry = Registry::default();
    registry
        .register(Arc::new(OpenAiOAuth::with_endpoints(
            format!("{}/codex", upstream.url),
            format!("{}/token", upstream.url),
        )))
        .unwrap();
    let gateway = Gateway::load(
        registry,
        store,
        Settings { config: Config::load(&config_path).unwrap(), config_path: Some(config_path), ..Settings::default() },
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, gateway.router().into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let client = proxi::gateway::http_client().unwrap();
    let base = format!("http://{address}/admin");
    let login = client
        .post(format!("{base}/session"))
        .json(&json!({"password":"test-dashboard-password"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200);
    let cookie = login.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    let boot = client
        .get(format!("{base}/bootstrap"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let token = boot["token"].as_str().unwrap();
    let get =
        |path: &str| client.get(format!("{base}/{path}")).header("x-proxi-admin", token).header("cookie", &cookie);
    let post =
        |path: &str| client.post(format!("{base}/{path}")).header("x-proxi-admin", token).header("cookie", &cookie);
    let initial = get("quota").send().await.unwrap().json::<Value>().await.unwrap();
    assert!(initial["accounts"][0]["usage"].is_null());
    assert_eq!(reading.calls.load(Ordering::SeqCst), 0);

    let response = post("quota/refresh").send().await.unwrap();
    assert_eq!(response.status(), 200);
    let quota = response.json::<Value>().await.unwrap();
    let windows = quota["accounts"][0]["usage"]["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0]["label"], "session");
    assert_eq!(windows[0]["remaining_percent"], 99.0);
    assert_eq!(windows[1]["label"], "week");
    assert_eq!(windows[1]["remaining_percent"], 78.0);
    assert!(quota["accounts"][0]["usage"]["observed"].is_string());
    let doctor = post("doctor").send().await.unwrap().json::<Value>().await.unwrap();
    let account = doctor["checks"].as_array().unwrap().iter().find(|check| check["name"] == "account").unwrap();
    assert!(account["problem"].is_null(), "{account}");
    let lines = account["lines"].to_string();
    assert!(lines.contains("session: 99% left"), "{lines}");
    assert!(lines.contains("week: 78% left"), "{lines}");

    reading.phase.store(1, Ordering::SeqCst);
    let quota = post("quota/refresh").send().await.unwrap().json::<Value>().await.unwrap();
    let windows = quota["accounts"][0]["usage"]["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0]["label"], "week");
    assert_eq!(windows[0]["remaining_percent"], 75.0);
    let observed = quota["accounts"][0]["usage"]["observed"].clone();
    reading.phase.store(2, Ordering::SeqCst);
    let failed = post("quota/refresh").send().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(failed["accounts"][0]["usage"]["observed"], observed);
    assert_eq!(failed["accounts"][0]["usage"]["windows"][0]["remaining_percent"], 75.0);
    assert_eq!(reading.writes.load(Ordering::SeqCst), 0, "Usage checks must not refresh tokens or spend resets");
    stop.send(()).unwrap();
    server.await.unwrap();
}
