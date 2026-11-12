//! A local 429 for accounts cooling after a spent plan window carries Claude's unified rate-limit headers.

mod common;

use axum::http::StatusCode;
use common::{call, gateway, reply, start, status};
use serde_json::json;

fn rejected(headers: &[(&'static str, String)], message: &str) -> axum::response::Response {
    let mut response = status(429, json!({"type":"error","error":{"type":"rate_limit_error","message":message}}));
    for (name, value) in headers {
        response.headers_mut().insert(*name, value.parse().unwrap());
    }
    response
}

fn request() -> serde_json::Value {
    json!({"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"question"}]})
}

#[tokio::test]
async fn a_spent_five_hour_window_is_answered_locally_with_unified_headers() {
    let reset = chrono::Utc::now().timestamp() + 3 * 3600;
    let upstream = start(vec![(
        "claude",
        reply(move |_, _| {
            rejected(
                &[
                    ("anthropic-ratelimit-unified-status", "rejected".into()),
                    ("anthropic-ratelimit-unified-5h-status", "rejected".into()),
                    ("anthropic-ratelimit-unified-5h-reset", reset.to_string()),
                    ("anthropic-ratelimit-unified-5h-utilization", "1.0".into()),
                    ("anthropic-ratelimit-unified-7d-status", "allowed".into()),
                    ("anthropic-ratelimit-unified-representative-claim", "five_hour".into()),
                    ("anthropic-ratelimit-unified-surprise", "not passed through".into()),
                ],
                "rate limited",
            )
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "claude")], "");
    let (code, _, _) = call(&gateway, "/v1/messages", request()).await;
    assert_eq!(code, StatusCode::TOO_MANY_REQUESTS);

    let (code, headers, text) = call(&gateway, "/v1/messages", request()).await;
    assert_eq!(code, StatusCode::TOO_MANY_REQUESTS, "{text}");
    assert_eq!(upstream.calls().len(), 1, "the second answer is local");
    let get = |name: &str| headers.get(format!("anthropic-ratelimit-unified-{name}")).map(|v| v.to_str().unwrap());
    assert_eq!(get("status"), Some("rejected"));
    assert_eq!(get("reset"), Some(reset.to_string().as_str()));
    assert_eq!(get("representative-claim"), Some("five_hour"));
    assert_eq!(get("5h-status"), Some("rejected"));
    assert_eq!(get("5h-utilization"), Some("1"));
    assert_eq!(get("7d-status"), Some("allowed"));
    assert_eq!(get("surprise"), None);
    let wait: i64 = headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((reset - chrono::Utc::now().timestamp() - wait).abs() < 60, "{wait}");
}

#[tokio::test]
async fn a_per_minute_limit_is_answered_locally_without_unified_headers() {
    let upstream = start(vec![(
        "claude",
        reply(|_, _| {
            rejected(
                &[("retry-after", "30".into())],
                "This request would exceed the requests per minute rate limit. Please try again later.",
            )
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "claude")], "");
    call(&gateway, "/v1/messages", request()).await;
    let (code, headers, _) = call(&gateway, "/v1/messages", request()).await;
    assert_eq!(code, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(upstream.calls().len(), 1);
    assert!(headers.contains_key("retry-after"));
    assert!(headers.keys().all(|name| !name.as_str().starts_with("anthropic-ratelimit-unified")));
}
