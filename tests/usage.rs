//! Routing by what each subscription has left, and spending banked resets and reset grants for used-up accounts.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use common::{Server, call, chatgpt, claude, claude_profile, start_with};
use serde_json::{Value, json};

/// Usage readings by account token, and what was spent to reset them.
#[derive(Clone, Default)]
struct Usage {
    /// A banked reset or a reset grant was spent.
    redeemed: Arc<AtomicBool>,
    consumed: Arc<Mutex<Vec<Value>>>,
}

/// ChatGPT usage by token: (used percent, window seconds, seconds to reset) per window, and banked resets.
async fn wham_usage(State(usage): State<Usage>, headers: HeaderMap) -> Json<Value> {
    let token = headers["authorization"].to_str().unwrap().trim_start_matches("Bearer ").to_string();
    let redeemed = usage.redeemed.load(Ordering::SeqCst);
    let (windows, credits, applicable): (&[(u64, u64, u64)], u64, u64) = match token.as_str() {
        "expiring" => (&[(40, 18_000, 1_800), (20, 604_800, 5 * 86_400)], 0, 0),
        "spent" => (&[(10, 18_000, 16_000), (85, 604_800, 6 * 86_400)], 0, 0),
        "nearly" => (&[(92, 18_000, 300), (20, 604_800, 5 * 86_400)], 0, 0),
        "fresh" => (&[(10, 18_000, 14_400), (20, 604_800, 5 * 86_400)], 0, 0),
        "full" => (&[(100, 18_000, 7_200)], 0, 0),
        "banked" if !redeemed => (&[(100, 604_800, 5 * 86_400)], 1, 1),
        "banked" => (&[(0, 604_800, 7 * 86_400)], 0, 0),
        "keep" => (&[(100, 604_800, 5 * 86_400)], 1, 0),
        _ => (&[], 0, 0),
    };
    let window = |index: usize| {
        windows.get(index).map(|(used, length, reset)| {
            json!({"used_percent":used,"limit_window_seconds":length,"reset_after_seconds":reset})
        })
    };
    let limited = windows.iter().any(|(used, _, _)| *used >= 100);
    Json(json!({
        "plan_type":"pro",
        "rate_limit":{"allowed":!limited,"limit_reached":limited,"primary_window":window(0),"secondary_window":window(1)},
        "rate_limit_reset_credits":{"available_count":credits,"applicable_available_count":applicable}
    }))
}

/// Claude usage: a used-up week with one reset grant until it is claimed, and the grant block when asked for it.
async fn claude_usage(State(usage): State<Usage>, RawQuery(query): RawQuery) -> Json<Value> {
    let claimed = usage.redeemed.load(Ordering::SeqCst);
    if query.is_some_and(|query| query.contains("cedar_ember=1")) {
        let grants = if claimed {
            json!([])
        } else {
            json!([{"id":"grant-1","resets_total":1,"resets_left":1,"usable_now":true,"use_requires_limit":true}])
        };
        return Json(
            json!({"cedar_ember":{"eligible":true,"at_limit":!claimed,"grants":grants,"next_grant_id":"grant-1"}}),
        );
    }
    let week = (Utc::now() + Duration::days(if claimed { 7 } else { 5 })).to_rfc3339();
    let hours = (Utc::now() + Duration::hours(3)).to_rfc3339();
    Json(json!({
        "five_hour":{"utilization":if claimed { 0.0 } else { 40.0 },"resets_at":hours},
        "seven_day":{"utilization":if claimed { 0.0 } else { 100.0 },"resets_at":week},
        "seven_day_opus":null
    }))
}

/// Records a spent reset or grant.
async fn redeem(usage: &Usage, body: Value) {
    usage.redeemed.store(true, Ordering::SeqCst);
    usage.consumed.lock().unwrap().push(body);
}

/// Serves `wham_usage` and `claude_usage`, ChatGPT's banked resets, and Claude's grants. Every account answers.
async fn upstream(usage: &Usage) -> Server {
    let routes = Router::new()
        .route("/wham/usage", get(wham_usage))
        .route(
            "/wham/rate-limit-reset-credits",
            get(|| async {
                let expires = (Utc::now() + Duration::days(10)).to_rfc3339();
                Json(json!({"credits":[{"id":"credit-1","status":"available","is_supported_by_plan":true,"expires_at":expires}],"available_count":1}))
            }),
        )
        .route(
            "/wham/rate-limit-reset-credits/consume",
            post(|State(usage): State<Usage>, Json(body): Json<Value>| async move {
                redeem(&usage, body).await;
                Json(json!({"code":"reset","windows_reset":1}))
            }),
        )
        .route("/api/oauth/usage", get(claude_usage))
        .route(
            "/api/organizations/11111111-2222-3333-4444-555555555555/reset_rate_limits",
            post(|State(usage): State<Usage>, Json(body): Json<Value>| async move {
                redeem(&usage, body).await;
                Json(json!({"result":"reset"}))
            }),
        )
        .with_state(usage.clone())
        .merge(claude_profile());
    let tokens = ["expiring", "spent", "nearly", "fresh", "full", "ready", "banked", "keep"];
    let mut handlers = tokens.into_iter().map(|token| (token, chatgpt())).collect::<Vec<_>>();
    handlers.push(("claude", claude()));
    start_with(handlers, routes).await
}

fn question() -> Value {
    json!({"model":"gpt-5.4","input":"question"})
}

#[tokio::test]
async fn new_sessions_use_capacity_that_resets_soonest() {
    let upstream = upstream(&Usage::default()).await;
    let accounts = [("openai-oauth", "spent"), ("openai-oauth", "expiring")];
    let (gateway, _dir) = common::gateway(&upstream, &accounts, "");
    gateway.read_usage(std::time::Duration::ZERO).await;
    assert!(gateway.usage("expiring").unwrap().summary(Utc::now()).contains("session: 60% left"));
    for _ in 0..3 {
        let (status, _, _) = call(&gateway, "/v1/responses", question()).await;
        assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(upstream.calls(), ["expiring", "expiring", "expiring"]);

    // Round-robin ignores usage.
    let upstream = self::upstream(&Usage::default()).await;
    let (gateway, _dir) = common::gateway(&upstream, &accounts, "[routing]\nstrategy = \"round-robin\"\n");
    gateway.read_usage(std::time::Duration::ZERO).await;
    for _ in 0..2 {
        call(&gateway, "/v1/responses", question()).await;
    }
    let mut used = upstream.calls();
    used.sort();
    assert_eq!(used, ["expiring", "spent"]);
}

#[tokio::test]
async fn an_account_near_its_limit_takes_new_sessions_only_when_nothing_else_has_room() {
    let upstream = upstream(&Usage::default()).await;
    let (gateway, _dir) = common::gateway(&upstream, &[("openai-oauth", "nearly"), ("openai-oauth", "fresh")], "");
    gateway.read_usage(std::time::Duration::ZERO).await;
    call(&gateway, "/v1/responses", question()).await;
    assert_eq!(upstream.calls(), ["fresh"]);
}

#[tokio::test]
async fn a_used_up_account_waits_for_its_reset_instead_of_running_on_extra_usage() {
    let upstream = upstream(&Usage::default()).await;
    let (gateway, _dir) = common::gateway(&upstream, &[("openai-oauth", "full"), ("openai-oauth", "ready")], "");
    gateway.read_usage(std::time::Duration::ZERO).await;
    for _ in 0..2 {
        call(&gateway, "/v1/responses", question()).await;
    }
    assert_eq!(upstream.calls(), ["ready", "ready"]);
    let (gateway, _dir) = common::gateway(&upstream, &[("openai-oauth", "full")], "");
    gateway.read_usage(std::time::Duration::ZERO).await;
    let (status, headers, _) = call(&gateway, "/v1/responses", question()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let wait = headers["retry-after"].to_str().unwrap().parse::<u64>().unwrap();
    assert!((7_000..=7_201).contains(&wait), "{wait}");
    // Extra usage as a fallback lets the account serve when nothing else can.
    let (gateway, _dir) =
        common::gateway(&upstream, &[("openai-oauth", "full")], "[routing]\nextra-usage = \"fallback\"\n");
    gateway.read_usage(std::time::Duration::ZERO).await;
    let (status, _, _) = call(&gateway, "/v1/responses", question()).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_banked_reset_is_spent_only_when_allowed_and_when_it_would_refresh_a_window() {
    let usage = Usage::default();
    let upstream = upstream(&usage).await;
    // When exhaustion spending is disabled, the used-up account waits.
    let disabled = "[banked-resets]\nwhen-usage-exhausted = false\nwhen-reset-expiring = false\n";
    let (gateway, _dir) = common::gateway(&upstream, &[("openai-oauth", "banked")], disabled);
    gateway.read_usage(std::time::Duration::ZERO).await;
    let (status, _, _) = call(&gateway, "/v1/responses", question()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(gateway.usage("banked").unwrap().summary(Utc::now()).contains("1 banked reset"));

    let enabled = "";
    // The backend says this reset would refresh nothing now, so it is kept.
    let (gateway, _dir) = common::gateway(&upstream, &[("openai-oauth", "keep")], enabled);
    gateway.read_usage(std::time::Duration::ZERO).await;
    let (status, _, _) = call(&gateway, "/v1/responses", question()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(usage.consumed.lock().unwrap().is_empty());

    let (gateway, _dir) = common::gateway(&upstream, &[("openai-oauth", "banked")], enabled);
    gateway.read_usage(std::time::Duration::ZERO).await;
    let (status, _, text) = call(&gateway, "/v1/responses", question()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let consumed = usage.consumed.lock().unwrap().clone();
    assert_eq!(consumed.len(), 1);
    // The request names the reset, so the backend does not pick another.
    assert_eq!(consumed[0].as_object().unwrap().len(), 2);
    assert_eq!(consumed[0]["credit_id"], "credit-1");
    assert!(uuid::Uuid::parse_str(consumed[0]["redeem_request_id"].as_str().unwrap()).is_ok());
    assert_eq!(upstream.calls(), ["banked"]);
}

#[tokio::test]
async fn a_claude_reset_grant_is_claimed_for_a_used_up_account() {
    let usage = Usage::default();
    let upstream = upstream(&usage).await;
    let (gateway, _dir) = common::gateway(&upstream, &[("anthropic-oauth", "claude")], "");
    gateway.read_usage(std::time::Duration::ZERO).await;
    let summary = gateway.usage("claude").unwrap().summary(Utc::now());
    assert!(summary.contains("session: 60% left") && summary.contains("week: 0% left"), "{summary}");
    assert!(summary.contains("1 banked reset"), "{summary}");

    let (status, _, text) = call(
        &gateway,
        "/v1/messages",
        json!({"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"question"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let claimed = usage.consumed.lock().unwrap().clone();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0]["program"], "cedar_ember");
    assert_eq!(claimed[0]["grant_id"], "grant-1");
    assert!(uuid::Uuid::parse_str(claimed[0]["request_id"].as_str().unwrap()).is_ok());
    assert!(gateway.usage("claude").unwrap().summary(Utc::now()).contains("week: 100% left"));
}
