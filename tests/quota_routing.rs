//! Routing considers both five-hour and weekly subscription limits.

mod common;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use common::{Server, call, chatgpt, start_with};
use serde_json::{Value, json};

/// Returns quota windows for each token. Both active accounts share exact reset times and session usage.
async fn usage(State(_): State<()>, headers: HeaderMap) -> Json<Value> {
    let token = headers["authorization"].to_str().unwrap().trim_start_matches("Bearer ");
    let used = match token {
        "a-tight" => (50, 80),
        "z-room" => (50, 10),
        "full" => (100, 10),
        _ => unreachable!(),
    };
    let next_hour = Utc::now().timestamp().div_euclid(3_600) * 3_600;
    let session_reset = next_hour + 3 * 3_600;
    let week_reset = next_hour + 5 * 24 * 3_600;
    Json(json!({
        "plan_type":"pro",
        "rate_limit":{"allowed":used.0 < 100,"limit_reached":used.0 >= 100,
            "primary_window":{"used_percent":used.0,"limit_window_seconds":18000,
                "reset_at":session_reset},
            "secondary_window":{"used_percent":used.1,"limit_window_seconds":604800,
                "reset_at":week_reset}},
        "rate_limit_reset_credits":{"available_count":0,"applicable_available_count":0}
    }))
}

#[tokio::test]
async fn weekly_capacity_changes_selection_without_routing_to_an_exhausted_account() {
    let routes = Router::new().route("/wham/usage", get(usage)).with_state(());
    let upstream: Server =
        start_with(vec![("a-tight", chatgpt()), ("z-room", chatgpt()), ("full", chatgpt())], routes).await;
    let accounts = [("openai-oauth", "a-tight"), ("openai-oauth", "z-room"), ("openai-oauth", "full")];
    let (gateway, _dir) = common::gateway(&upstream, &accounts, "[routing]\nweekly-pacing = false\n");
    gateway.read_usage(std::time::Duration::ZERO).await;

    // The old earliest-reset score would tie the healthy accounts and pick `a-tight` by name. The weekly window
    // puts `z-room` first. The exhausted account stays behind both.
    for _ in 0..2 {
        let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
        assert_eq!(status, StatusCode::OK, "{text}");
    }
    assert_eq!(upstream.calls(), ["z-room", "z-room"]);
}
