//! A spent ChatGPT plan allowance, whether Codex's usage limit or the allowance a plan shares with other apps, rests
//! the whole account until the reset time the error names, however the error arrives.

mod common;

use axum::http::StatusCode;
use common::{call, gateway, reply, sse, start, status};
use serde_json::{Value, json};

const FILL_FIRST: &str = "[routing]\nstrategy = \"fill-first\"\n";

fn shared_limit(reset: Value) -> Value {
    let mut error =
        json!({"code":"subscription_sharing_usage_limit_exceeded","message":"You have reached your usage limit."});
    error.as_object_mut().unwrap().extend(reset.as_object().unwrap().clone());
    error
}

/// The ways the limit reaches proxi: an HTTP error, and a stream that fails before any output.
fn refusals() -> Vec<axum::response::Response> {
    let resets_at = chrono::Utc::now().timestamp() + 7200;
    vec![
        status(429, json!({"error":shared_limit(json!({"resets_in_seconds":7200}))})),
        sse(&[
            json!({"type":"response.created","response":{"id":"resp-0","status":"in_progress"}}),
            json!({"type":"response.failed","response":{"id":"resp-0","status":"failed",
                "error":shared_limit(json!({"resets_at":resets_at}))}}),
        ]),
        sse(&[{
            let mut event = shared_limit(json!({"resets_in_seconds":7200}));
            event["type"] = "error".into();
            event
        }]),
    ]
}

fn ask(model: &str) -> Value {
    json!({"model":model,"input":"question","stream":true})
}

#[tokio::test]
async fn a_spent_shared_allowance_moves_the_request_and_keeps_the_account_out_for_other_models() {
    for index in 0..refusals().len() {
        let spent = reply(move |_, _| refusals().remove(index));
        let upstream = start(vec![("a", spent), ("b", common::chatgpt())]).await;
        let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "a"), ("openai-oauth", "b")], FILL_FIRST);
        let (code, _, text) = call(&gateway, "/v1/responses", ask("gpt-5.4")).await;
        assert_eq!(code, StatusCode::OK, "{index}: {text}");
        let (code, _, text) = call(&gateway, "/v1/responses", ask("gpt-5.5")).await;
        assert_eq!(code, StatusCode::OK, "{index}: {text}");
        assert_eq!(upstream.calls(), ["a", "b", "b"], "{index}");
    }
}

#[tokio::test]
async fn a_spent_shared_allowance_waits_for_the_reset_it_names() {
    for index in 0..refusals().len() {
        let spent = reply(move |_, _| refusals().remove(index));
        let upstream = start(vec![("a", spent)]).await;
        let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "a")], "");
        let (code, headers, text) = call(&gateway, "/v1/responses", ask("gpt-5.4")).await;
        assert_eq!(code, StatusCode::TOO_MANY_REQUESTS, "{index}: {text}");
        // Two hours, not the half hour a limit without a reset time gets.
        let wait: u64 = headers["retry-after"].to_str().unwrap().parse().unwrap();
        assert!((7100..=7201).contains(&wait), "{index}: {wait}");
    }
}
