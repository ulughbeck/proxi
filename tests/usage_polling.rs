//! Usage endpoint cooldowns do not change request routing or discard earlier readings.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use proxi::providers::{AnthropicOAuth, Provider};
use serde_json::json;

#[derive(Clone, Default)]
struct Probe {
    calls: Arc<Mutex<Vec<String>>>,
    failure: Arc<Mutex<Option<String>>>,
    grants_only: bool,
}

async fn usage(State(probe): State<Probe>, headers: HeaderMap, RawQuery(query): RawQuery) -> Response {
    let token = headers["authorization"].to_str().unwrap().trim_start_matches("Bearer ").to_owned();
    probe.calls.lock().unwrap().push(token.clone());
    if token == "limited"
        && (!probe.grants_only || query.is_some())
        && let Some(wait) = probe.failure.lock().unwrap().as_ref()
    {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", wait.clone())],
            Json(json!({"error":{"message":"Rate limited. Please try again later."}})),
        )
            .into_response();
    }
    Json(json!({"five_hour":{"utilization":23,"resets_at":"2030-01-01T05:00:00Z"}})).into_response()
}

async fn upstream(probe: &Probe) -> common::Server {
    common::start_with(
        vec![("limited", common::claude()), ("ready", common::claude())],
        Router::new().route("/api/oauth/usage", get(usage)).with_state(probe.clone()),
    )
    .await
}

#[tokio::test]
async fn usage_errors_preserve_retry_after_seconds_and_http_dates() {
    let probe = Probe::default();
    let upstream = upstream(&probe).await;
    let provider = AnthropicOAuth::with_endpoints(&upstream.url, format!("{}/token", upstream.url));
    let client = proxi::gateway::http_client().unwrap();
    let credentials = common::credentials("limited");
    let date = (chrono::Utc::now() + chrono::Duration::hours(1)).format("%a, %d %b %Y %H:%M:%S GMT").to_string();
    for (header, range) in [
        ("600".to_owned(), Some(600.0..=600.0)),
        ("0.5".to_owned(), Some(0.5..=0.5)),
        (date, Some(3590.0..=3600.0)),
        ("0".to_owned(), Some(0.0..=0.0)),
        ("invalid".to_owned(), None),
        ("-1".to_owned(), None),
    ] {
        *probe.failure.lock().unwrap() = Some(header);
        let error = provider.read_usage(&client, &credentials, None).await.unwrap_err();
        assert_eq!(error.status(), 429);
        assert_eq!(error.to_string(), "Rate limited. Please try again later.");
        match range {
            Some(range) => assert!(range.contains(&error.retry_after().unwrap().as_secs_f64())),
            None => assert!(error.retry_after().is_none()),
        }
    }
}

#[tokio::test]
async fn queued_refreshes_respect_the_wait_and_leave_other_accounts_and_routing_available() {
    let probe = Probe::default();
    let upstream = upstream(&probe).await;
    let (gateway, _home) = common::gateway(
        &upstream,
        &[("anthropic-oauth", "limited"), ("anthropic-oauth", "ready")],
        "[routing]\nstrategy = \"fill-first\"\n",
    );
    gateway.read_usage(Duration::ZERO).await;
    let original = gateway.usage("limited").unwrap();
    *probe.failure.lock().unwrap() = Some("3600".into());
    // Both callers queue before the first failed response sets the cooldown.
    tokio::join!(gateway.read_usage(Duration::ZERO), gateway.read_usage(Duration::ZERO));
    let failed = gateway.usage("limited").unwrap();
    assert_eq!(failed.windows, original.windows);
    assert_eq!(failed.observed, original.observed);
    assert!(failed.report.is_none());
    assert_eq!(failed.retry_after, Some(Duration::from_secs(3600)));
    assert!(!failed.exhausted(chrono::Utc::now()));
    assert_eq!(probe.calls.lock().unwrap().iter().filter(|token| *token == "limited").count(), 3);
    assert_eq!(probe.calls.lock().unwrap().iter().filter(|token| *token == "ready").count(), 6);

    *probe.failure.lock().unwrap() = None;
    gateway.read_usage(Duration::ZERO).await;
    // Skipped checks must not move the deadline forward.
    assert_eq!(gateway.usage("limited").unwrap().polled, failed.polled);
    assert_eq!(probe.calls.lock().unwrap().iter().filter(|token| *token == "limited").count(), 3);
    assert_eq!(probe.calls.lock().unwrap().iter().filter(|token| *token == "ready").count(), 8);
    let (status, _, _) = common::call(
        &gateway,
        "/v1/messages",
        json!({"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"hello"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(upstream.calls(), ["limited"]);
}

#[tokio::test]
async fn polling_resumes_after_the_deadline_and_clears_the_wait() {
    let probe = Probe::default();
    *probe.failure.lock().unwrap() = Some("1".into());
    let upstream = upstream(&probe).await;
    let (gateway, _home) = common::gateway(&upstream, &[("anthropic-oauth", "limited")], "");
    gateway.read_usage(Duration::ZERO).await;
    *probe.failure.lock().unwrap() = None;
    gateway.read_usage(Duration::ZERO).await;
    assert_eq!(probe.calls.lock().unwrap().len(), 1);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    gateway.read_usage(Duration::ZERO).await;
    let recovered = gateway.usage("limited").unwrap();
    assert!(recovered.retry_after.is_none());
    assert!(recovered.report.is_some());
    assert_eq!(probe.calls.lock().unwrap().len(), 3);
    gateway.read_usage(Duration::ZERO).await;
    assert_eq!(probe.calls.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn a_throttled_grants_check_defers_polling_without_losing_successful_usage() {
    let probe = Probe { grants_only: true, ..Default::default() };
    *probe.failure.lock().unwrap() = Some("600".into());
    let upstream = upstream(&probe).await;
    let (gateway, _home) = common::gateway(&upstream, &[("anthropic-oauth", "limited")], "");
    gateway.read_usage(Duration::ZERO).await;
    let reading = gateway.usage("limited").unwrap();
    assert_eq!(reading.windows[0].used, 0.23);
    assert!(reading.report.is_some());
    assert_eq!(reading.retry_after, Some(Duration::from_secs(600)));
    gateway.read_usage(Duration::ZERO).await;
    assert_eq!(probe.calls.lock().unwrap().len(), 2);
    assert_eq!(gateway.usage("limited").unwrap(), reading);
}
