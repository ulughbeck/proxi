//! Spending banked resets, which cannot be undone: only on a reading taken just before, one at a time, and only on
//! accounts routing may use.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use common::Server;
use proxi::auth::{Credentials, Store};
use proxi::providers::{OpenAiOAuth, Registry};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};
use tower::ServiceExt;

/// A ChatGPT backend with one account's usage and banked resets.
#[derive(Clone, Default)]
struct Upstream {
    /// The `wham/usage` answer. `None` fails the reading.
    usage: Arc<Mutex<Option<Value>>>,
    /// When the banked reset expires.
    expires_in: Arc<Mutex<Option<Duration>>>,
    reads: Arc<AtomicUsize>,
    spent: Arc<AtomicUsize>,
}

impl Upstream {
    fn answer(&self, usage: Option<Value>) {
        *self.usage.lock().unwrap() = usage;
    }
}

/// A week used to `percent`, resetting in five days, with `banked` resets that would refresh it.
fn week(percent: u64, banked: u64) -> Value {
    let limited = percent >= 100;
    json!({
        "plan_type": "pro",
        "rate_limit": {
            "allowed": !limited, "limit_reached": limited,
            "primary_window": {"used_percent": percent, "limit_window_seconds": 604_800, "reset_after_seconds": 5 * 86_400},
        },
        "rate_limit_reset_credits": {"available_count": banked, "applicable_available_count": banked},
    })
}

async fn server(upstream: Upstream) -> Server {
    let router = Router::new()
        .route(
            "/wham/usage",
            get(|State(upstream): State<Upstream>| async move {
                upstream.reads.fetch_add(1, Ordering::SeqCst);
                let usage = upstream.usage.lock().unwrap().clone();
                match usage {
                    Some(usage) => Json(usage).into_response(),
                    None => (StatusCode::BAD_GATEWAY, Json(json!({"error":{"message":"unavailable"}}))).into_response(),
                }
            }),
        )
        .route(
            "/wham/rate-limit-reset-credits",
            get(|State(upstream): State<Upstream>| async move {
                let expires = Utc::now() + upstream.expires_in.lock().unwrap().unwrap_or(Duration::days(10));
                Json(json!({"credits":[{"id":"credit-1","status":"available","expires_at":expires.to_rfc3339()}]}))
            }),
        )
        .route(
            "/wham/rate-limit-reset-credits/consume",
            post(|State(upstream): State<Upstream>| async move {
                upstream.spent.fetch_add(1, Ordering::SeqCst);
                upstream.answer(Some(week(0, 0)));
                Json(json!({"code":"reset","windows_reset":1}))
            }),
        )
        .with_state(upstream);
    common::start_with(vec![("token", common::chatgpt())], router).await
}

/// A gateway with one ChatGPT account, `chatgpt`, and these settings.
fn gateway(server: &Server, settings: &str) -> (Arc<Gateway>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    let mut registry = Registry::default();
    registry.register(Arc::new(OpenAiOAuth::with_endpoints(&server.url, format!("{}/token", server.url)))).unwrap();
    let credentials = Credentials { expires_at: Some(Utc::now() + Duration::days(30)), ..common::credentials("token") };
    store.insert("openai-oauth", credentials, Some("chatgpt")).unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, settings).unwrap();
    let config = proxi::config::Config::load(&path).unwrap();
    let settings = Settings { config, config_path: Some(path), ..Settings::default() };
    (Gateway::load(registry, store, settings).unwrap(), dir)
}

const SPEND: &str = "[banked-resets]\nredeem = \"when-exhausted\"\n";

async fn ask(gateway: &Arc<Gateway>) -> StatusCode {
    let request = Request::post("/v1/responses")
        .header("content-type", "application/json")
        .body(Body::from(json!({"model":"gpt-5.4","input":"question"}).to_string()))
        .unwrap();
    gateway.router().oneshot(request).await.unwrap().status()
}

#[tokio::test]
async fn a_failed_usage_reading_keeps_the_reset_and_is_not_repeated_on_every_request() {
    let upstream = Upstream::default();
    let server = server(upstream.clone()).await;
    let (gateway, _dir) = gateway(&server, SPEND);
    upstream.answer(Some(week(100, 1)));
    gateway.read_usage(std::time::Duration::ZERO).await;
    assert!(gateway.usage("chatgpt").unwrap().summary(Utc::now()).contains("1 banked reset"));
    let reads = upstream.reads.load(Ordering::SeqCst);

    // The cached reading still shows a used-up week with a reset, but the reading taken before spending fails.
    upstream.answer(None);
    for _ in 0..3 {
        assert_eq!(ask(&gateway).await, StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 0);
    assert_eq!(upstream.reads.load(Ordering::SeqCst), reads + 1);
}

#[tokio::test]
async fn a_reset_is_spent_only_while_a_new_reading_still_calls_for_it_and_only_once() {
    let upstream = Upstream::default();
    let server = server(upstream.clone()).await;

    // The week reset elsewhere after the last reading, so the request runs without spending anything.
    let (gateway, _dir) = gateway(&server, SPEND);
    upstream.answer(Some(week(100, 1)));
    gateway.read_usage(std::time::Duration::ZERO).await;
    upstream.answer(Some(week(0, 1)));
    assert_eq!(ask(&gateway).await, StatusCode::OK);
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 0);

    // Requests that all find the account used up spend one reset between them, and all are served.
    let (gateway, _dir) = self::gateway(&server, SPEND);
    upstream.answer(Some(week(100, 1)));
    gateway.read_usage(std::time::Duration::ZERO).await;
    let statuses = futures_util::future::join_all((0..4).map(|_| ask(&gateway))).await;
    assert_eq!(statuses, [StatusCode::OK; 4]);
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_websocket_turn_spends_a_reset_as_an_http_request_does() {
    let upstream = Upstream::default();
    let server = server(upstream.clone()).await;
    let (gateway, _dir) = gateway(&server, SPEND);
    upstream.answer(Some(week(100, 1)));
    gateway.read_usage(std::time::Duration::ZERO).await;
    let proxy = common::serve(gateway.router()).await;
    let mut ws = common::connect(&proxy).await;
    common::send_event(&mut ws, json!({"type":"response.create","model":"gpt-5.4","input":"question"})).await;
    let events = common::until_done(&mut ws).await;
    assert_eq!(events.last().unwrap()["type"], "response.completed", "{events:?}");
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_expiring_reset_is_not_spent_on_a_disabled_account() {
    let upstream = Upstream::default();
    let server = server(upstream.clone()).await;
    *upstream.expires_in.lock().unwrap() = Some(Duration::hours(12));
    upstream.answer(Some(week(80, 1)));
    let settings = |disabled: bool| format!("{SPEND}[accounts.chatgpt]\ndisabled = {disabled}\n");
    let (gateway, dir) = gateway(&server, &settings(true));
    gateway.read_usage(std::time::Duration::ZERO).await;
    gateway.tend_resets().await;
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 0);

    // Once the account is back in use, a reset that would otherwise be lost is spent.
    std::fs::write(dir.path().join("config.toml"), settings(false)).unwrap();
    gateway.reload_config();
    gateway.tend_resets().await;
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_reset_is_never_spent_while_spending_is_off() {
    let upstream = Upstream::default();
    let server = server(upstream.clone()).await;
    *upstream.expires_in.lock().unwrap() = Some(Duration::hours(12));
    upstream.answer(Some(week(100, 1)));
    let (gateway, _dir) = gateway(&server, "");
    gateway.read_usage(std::time::Duration::ZERO).await;
    gateway.tend_resets().await;
    assert_eq!(ask(&gateway).await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 0);
}
