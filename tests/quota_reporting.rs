//! Raw quota reports stay available for read-only management views without changing routing usage.

mod common;

use axum::Json;
use axum::Router;
use axum::http::{HeaderMap, HeaderValue};
use axum::routing::get;
use chrono::Utc;
use proxi::auth::Credentials;
use proxi::providers::{AnthropicApi, AnthropicOAuth, OpenAiApi, OpenAiOAuth, Provider};
use proxi::usage::QuotaSource;
use serde_json::json;

#[tokio::test]
async fn claude_report_keeps_session_weekly_and_scoped_limits_without_routing_them() {
    let response = json!({
        "five_hour":{"utilization":20.0,"resets_at":"2030-01-01T05:00:00Z"},
        "seven_day":{"utilization":40.0,"resets_at":"2030-01-07T00:00:00Z"},
        "seven_day_opus":{"utilization":91.0,"resets_at":"2030-01-07T00:00:00Z"},
        "limits":[{"kind":"weekly_scoped","percent":98,"scope":{"model":{"display_name":"Opus"}}}],
        "extra_usage":{"is_enabled":true,"monthly_limit":100}
    });
    let payload = response.clone();
    let routes = Router::new().route(
        "/api/oauth/usage",
        get(move || {
            let payload = payload.clone();
            async move { Json(payload) }
        }),
    );
    let server = common::serve(routes).await;
    let provider = AnthropicOAuth::with_endpoints(&server.url, format!("{}/token", server.url));
    let client = proxi::gateway::http_client().unwrap();
    let credentials = Credentials { access_token: proxi::auth::Secret::new("token"), ..Credentials::default() };

    let mut usage = provider.read_usage(&client, &credentials, None).await.unwrap().unwrap();
    assert_eq!(usage.report.as_ref().unwrap().usage, response);
    assert_eq!(usage.report.as_ref().unwrap().credits, None);
    assert_eq!(usage.windows.iter().map(|window| window.used).collect::<Vec<_>>(), [0.2, 0.4]);
    assert_eq!(usage.fullest(Utc::now()), 0.4);

    // A response header updates routing windows, but keeps the poll-only raw report.
    let report = usage.report.clone();
    let mut headers = HeaderMap::new();
    headers.insert("anthropic-ratelimit-unified-5h-utilization", HeaderValue::from_static("0.1"));
    headers.insert("anthropic-ratelimit-unified-5h-reset", HeaderValue::from_static("2030-01-01T01:00:00Z"));
    usage.observe(AnthropicOAuth::default().usage_from_headers(&headers).unwrap());
    assert_eq!(usage.report, report);
    assert_eq!(usage.windows.len(), 1);
}

#[tokio::test]
async fn claude_scoped_only_payload_still_has_a_report() {
    let response = json!({
        "five_hour":null,
        "seven_day":null,
        "limits":[{"kind":"weekly_scoped","percent":88,"scope":{"model":{"display_name":"Opus"}}}]
    });
    let payload = response.clone();
    let routes = Router::new().route(
        "/api/oauth/usage",
        get(move || {
            let payload = payload.clone();
            async move { Json(payload) }
        }),
    );
    let server = common::serve(routes).await;
    let provider = AnthropicOAuth::with_endpoints(&server.url, format!("{}/token", server.url));
    let client = proxi::gateway::http_client().unwrap();
    let credentials = Credentials { access_token: proxi::auth::Secret::new("token"), ..Credentials::default() };

    let usage = provider.read_usage(&client, &credentials, None).await.unwrap().unwrap();
    assert_eq!(usage.report.as_ref().unwrap().usage, response);
    assert!(usage.windows.is_empty());
}

#[tokio::test]
async fn codex_report_keeps_usage_and_credits_while_routing_uses_normal_fractions() {
    let usage_response = json!({
        "plan_type":"pro",
        "rate_limit":{"allowed":true,"limit_reached":false,"primary_window":{"used_percent":23,"limit_window_seconds":18000,"reset_after_seconds":3600},"secondary_window":{"used_percent":61,"limit_window_seconds":604800,"reset_after_seconds":86400}},
        "rate_limit_reset_credits":{"available_count":1,"applicable_available_count":1},
        "unknown_vendor_field":{"retained":true}
    });
    let credits_response = json!({"credits":[{"id":"credit-1","status":"available","expires_at":"2030-01-01T00:00:00Z","vendor_field":"retained"}],"page":1});
    let usage_payload = usage_response.clone();
    let credits_payload = credits_response.clone();
    let routes = Router::new()
        .route(
            "/backend-api/wham/usage",
            get(move || {
                let payload = usage_payload.clone();
                async move { Json(payload) }
            }),
        )
        .route(
            "/backend-api/wham/rate-limit-reset-credits",
            get(move || {
                let payload = credits_payload.clone();
                async move { Json(payload) }
            }),
        );
    let server = common::serve(routes).await;
    let provider =
        OpenAiOAuth::with_endpoints(format!("{}/backend-api/codex", server.url), format!("{}/token", server.url));
    let client = proxi::gateway::http_client().unwrap();
    let credentials = Credentials { access_token: proxi::auth::Secret::new("token"), ..Credentials::default() };

    let usage = provider.read_usage(&client, &credentials, None).await.unwrap().unwrap();
    let report = usage.report.as_ref().unwrap();
    assert_eq!(report.usage, usage_response);
    assert_eq!(report.credits, Some(credits_response));
    assert_eq!(usage.windows.iter().map(|window| window.used).collect::<Vec<_>>(), [0.23, 0.61]);
    assert_eq!(usage.fullest(Utc::now()), 0.61);
    assert_eq!(usage.resets.len(), 1);
}

#[test]
fn only_subscription_providers_advertise_quota_reports() {
    assert_eq!(AnthropicOAuth::default().quota_source(), Some(QuotaSource::Claude));
    assert_eq!(OpenAiOAuth::default().quota_source(), Some(QuotaSource::Codex));
    assert_eq!(AnthropicApi::with_endpoint("http://localhost").quota_source(), None);
    assert_eq!(OpenAiApi::with_endpoint("http://localhost").quota_source(), None);
}
