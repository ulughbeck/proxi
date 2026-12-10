//! What a client waits for when every account is cooling down, and how an error event's nested headers set it.

mod common;

use axum::http::StatusCode;
use common::{call, gateway, reply, sse, start, status};
use serde_json::json;

fn rate_limited(seconds: u64) -> axum::response::Response {
    let mut response = status(429, json!({"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}));
    response.headers_mut().insert("retry-after", seconds.to_string().parse().unwrap());
    response
}

fn messages() -> serde_json::Value {
    json!({"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"question"}]})
}

fn retry_after(headers: &axum::http::HeaderMap) -> i64 {
    headers["retry-after"].to_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn the_final_rate_limit_waits_for_the_soonest_account_to_recover() {
    // The last account tried asks for an hour, but the first is back in ten minutes.
    let upstream =
        start(vec![("a-soon", reply(|_, _| rate_limited(600))), ("b-later", reply(|_, _| rate_limited(3600)))]).await;
    let accounts = [("anthropic-oauth", "a-soon"), ("anthropic-oauth", "b-later")];
    let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\n");
    let (code, headers, text) = call(&gateway, "/v1/messages", messages()).await;
    assert_eq!(code, StatusCode::TOO_MANY_REQUESTS, "{text}");
    assert_eq!(upstream.calls(), ["a-soon", "b-later"]);
    assert!((590..=720).contains(&retry_after(&headers)), "{headers:?}");
    assert!(text.contains("resets in 1"), "{text}");

    // Later requests are answered locally, with the wait in the message because Claude Code ignores Retry-After.
    let (code, headers, text) = call(&gateway, "/v1/messages", messages()).await;
    assert_eq!(code, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(upstream.calls().len(), 2);
    assert!(text.contains("are cooling down (resets in "), "{text}");
    assert!((580..=720).contains(&retry_after(&headers)));
}

#[tokio::test]
async fn a_rate_limit_with_an_account_left_keeps_the_upstream_wait() {
    // The attempt limit stops the request after the first account, while the second is still uncooled. The pool's
    // recovery is then not the answer, so the client gets the upstream's own wait and message.
    let upstream = start(vec![("a-limited", reply(|_, _| rate_limited(600))), ("b-ok", common::claude())]).await;
    let accounts = [("anthropic-oauth", "a-limited"), ("anthropic-oauth", "b-ok")];
    let config = "[routing]\nstrategy = \"fill-first\"\nmax-attempts = 1\n";
    let (gateway, _dir) = gateway(&upstream, &accounts, config);
    let (code, headers, text) = call(&gateway, "/v1/messages", messages()).await;
    assert_eq!(code, StatusCode::TOO_MANY_REQUESTS, "{text}");
    assert_eq!(upstream.calls(), ["a-limited"]);
    // Anthropic adds up to 30 seconds of jitter to a wait.
    assert!((600..=631).contains(&retry_after(&headers)), "{headers:?}");
    assert!(text.contains("slow down") && !text.contains("resets in"), "{text}");

    // The next request takes the account that is left.
    let (code, _, text) = call(&gateway, "/v1/messages", messages()).await;
    assert_eq!(code, StatusCode::OK, "{text}");
    assert_eq!(upstream.calls(), ["a-limited", "b-ok"]);
}

fn overloaded(headers: serde_json::Value) -> axum::response::Response {
    sse(&[
        json!({"type":"error","error":{"type":"server_error","code":"server_is_overloaded","message":"overloaded","headers":headers}}),
    ])
}

#[tokio::test]
async fn an_error_event_waits_as_its_nested_headers_say() {
    let upstream = start(vec![("overloaded", reply(|_, _| overloaded(json!({"retry-after":"326"}))))]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "overloaded")], "");
    let (code, headers, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{text}");
    assert_eq!(retry_after(&headers), 326, "{text}");
}

#[tokio::test]
async fn an_overload_waits_for_the_soonest_account_rather_than_the_last_one() {
    let upstream = start(vec![
        ("a-soon", reply(|_, _| overloaded(json!({"retry-after":"30"})))),
        ("b-later", reply(|_, _| overloaded(json!({"retry-after":"600"})))),
    ])
    .await;
    let accounts = [("openai-oauth", "a-soon"), ("openai-oauth", "b-later")];
    let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\n");
    let (code, headers, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{text}");
    assert_eq!(upstream.calls(), ["a-soon", "b-later"]);
    assert!((29..=31).contains(&retry_after(&headers)), "{headers:?}");
}

#[tokio::test]
async fn an_overload_with_an_untried_account_left_asks_for_no_wait() {
    let upstream = start(vec![
        ("a-overloaded", reply(|_, _| overloaded(json!({"retry-after":"600"})))),
        ("b-ok", reply(|_, _| overloaded(json!({})))),
    ])
    .await;
    let accounts = [("openai-oauth", "a-overloaded"), ("openai-oauth", "b-ok")];
    let config = "[routing]\nstrategy = \"fill-first\"\nmax-attempts = 1\n";
    let (gateway, _dir) = gateway(&upstream, &accounts, config);
    let (code, headers, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{text}");
    assert_eq!(upstream.calls(), ["a-overloaded"]);
    assert!(!headers.contains_key("retry-after"), "{headers:?}");
}

#[tokio::test]
async fn a_relayed_overload_body_drops_the_wait_when_an_untried_account_is_ready() {
    let overloaded = || {
        let wait = json!({"retry-after":"600","retry-after-ms":"600000"});
        let mut response = status(
            503,
            json!({"headers":wait,"error":{"type":"service_unavailable_error","code":"server_is_overloaded",
                "message":"overloaded","headers":wait}}),
        );
        response.headers_mut().insert("retry-after", "600".parse().unwrap());
        response
    };
    let upstream = start(vec![("a-overloaded", reply(move |_, _| overloaded())), ("b-ok", common::chatgpt())]).await;
    let accounts = [("openai-oauth", "a-overloaded"), ("openai-oauth", "b-ok")];
    let config = "[routing]\nstrategy = \"fill-first\"\nmax-attempts = 1\n";
    let (gateway, _dir) = gateway(&upstream, &accounts, config);
    let (code, headers, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{text}");
    assert!(!headers.contains_key("retry-after"), "{headers:?}");
    // The body the native client reads names no wait either.
    let body: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["error"]["code"], "server_is_overloaded", "{text}");
    assert!(body.get("headers").is_none() && body["error"].get("headers").is_none(), "{text}");
}
