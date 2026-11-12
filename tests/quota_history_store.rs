use chrono::{TimeZone, Utc};
use http_body_util::BodyExt;
use proxi::observability::{Database, LogStore};
use proxi::usage::{Usage, Window};

fn reading(at: i64, used: f64) -> Usage {
    Usage {
        observed: Some(Utc.timestamp_millis_opt(at).unwrap()),
        windows: vec![Window {
            used,
            length: std::time::Duration::from_secs(18_000),
            resets_at: Utc.timestamp_millis_opt(at + 3_600_000).unwrap(),
        }],
        ..Default::default()
    }
}

#[tokio::test]
async fn persists_valid_samples_and_ignores_duplicate_stale_and_invalid_readings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("logs.sqlite");
    let logs = LogStore::open(&path, &Default::default()).unwrap();
    let at = Utc::now().timestamp_millis() - 600_000;
    logs.quota_sample("acct", "claude", &reading(at, 0.2));
    logs.quota_sample("acct", "claude", &reading(at + 100_000, 0.3));
    logs.quota_sample("acct", "claude", &reading(at - 100_000, 0.4));
    logs.quota_sample("acct", "claude", &reading(at + 300_000, f64::NAN));
    let mut zero = reading(at + 300_000, 0.4);
    zero.windows[0].length = std::time::Duration::ZERO;
    logs.quota_sample("acct", "claude", &zero);
    logs.quota_sample("acct", "claude", &reading(at + 300_000, 0.5));
    logs.flush().await.unwrap();

    let samples = Database::open(&path).unwrap().quota_samples(0).unwrap();
    assert_eq!(samples.len(), 2);
    assert_eq!(samples[0].at, at);
    assert_eq!(samples[1].at, at + 300_000);
    assert_eq!(samples[0].windows[0].used, 0.2);
    assert_eq!(Database::open(&path).unwrap().quota_samples(at + 1).unwrap().len(), 1);
    drop(logs);
    let reopened = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Ok(logs) = LogStore::open(&path, &Default::default()) {
                break logs;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the log writer did not release its lock");
    reopened.quota_sample("acct", "claude", &reading(at + 400_000, 0.6));
    reopened.quota_sample("acct", "claude", &reading(at + 600_000, 0.7));
    reopened.flush().await.unwrap();
    let samples = Database::open(&path).unwrap().quota_samples(0).unwrap();
    assert_eq!(samples.len(), 3);
    assert_eq!(samples[2].at, at + 600_000);
    assert_eq!(samples[2].windows[0].used, 0.7);
}

#[tokio::test]
async fn empty_observed_readings_are_saved_and_retention_prunes_old_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("logs.sqlite");
    let config = proxi::config::Observability { retention_days: 1, ..Default::default() };
    let logs = LogStore::open(&path, &config).unwrap();
    let old = Utc::now().timestamp_millis() - 2 * 86_400_000;
    logs.quota_sample(
        "acct",
        "codex",
        &Usage { observed: Some(Utc.timestamp_millis_opt(old).unwrap()), ..Default::default() },
    );
    let now = Utc::now().timestamp_millis();
    logs.quota_sample(
        "acct",
        "codex",
        &Usage { observed: Some(Utc.timestamp_millis_opt(now).unwrap()), ..Default::default() },
    );
    logs.flush().await.unwrap();
    let samples = Database::open(&path).unwrap().quota_samples(0).unwrap();
    assert_eq!(samples.len(), 1);
    assert!(samples[0].windows.is_empty());
    assert!(samples[0].at >= now - 1_000);
}
mod common;

use axum::body::Body;
use axum::http::HeaderValue;
use proxi::{Gateway, Settings};
use serde_json::json;
use tower::ServiceExt;

#[tokio::test]
async fn mock_response_headers_reach_quota_history_without_extra_upstream_calls() {
    let upstream = common::start(vec![(
        "claude",
        common::reply(|_, body| {
            let mut response = common::claude_hello(&body);
            response
                .headers_mut()
                .insert("anthropic-ratelimit-unified-5h-utilization", HeaderValue::from_static("0.25"));
            response
                .headers_mut()
                .insert("anthropic-ratelimit-unified-5h-reset", HeaderValue::from_static("2030-01-01T05:00:00Z"));
            response
        }),
    )])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("logs.sqlite");
    let logs = LogStore::open(&path, &Default::default()).unwrap();
    let store = common::store(&dir);
    store.insert("anthropic-oauth", common::credentials("claude"), Some("claude")).unwrap();
    let gateway = Gateway::load(
        common::registry(&upstream.url),
        store,
        Settings { logs: Some(logs.clone()), ..Default::default() },
    )
    .unwrap();
    let request = common::request("/v1/messages")
        .body(Body::from(
            json!({"model":"claude-sonnet-4-6","max_tokens":32,"messages":[{"role":"user","content":"hello"}]})
                .to_string(),
        ))
        .unwrap();
    let response = gateway.router().oneshot(request).await.unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    response.into_body().collect().await.unwrap();
    logs.flush().await.unwrap();

    let samples = Database::open(&path).unwrap().quota_samples(0).unwrap();
    assert_eq!(upstream.calls().len(), 1);
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].account, "claude");
    assert_eq!(samples[0].provider, "anthropic-oauth");
    assert_eq!(samples[0].windows.len(), 1);
    assert_eq!(samples[0].windows[0].used, 0.25);
}
