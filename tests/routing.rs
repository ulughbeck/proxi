//! Which accounts a request tries, and how failures change routing for later requests.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use common::{
    after, call, chatgpt, claude_hello, gateway, handle, limited, reply, request, responses_hello, responses_text,
    send, sse, start, status, usage_limit,
};
use serde_json::json;

fn api_text(text: &str) -> axum::response::Response {
    status(
        200,
        json!({"id":"resp-1","object":"response","status":"completed","output":[
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}]}),
    )
}

#[tokio::test]
async fn rate_limits_fail_over_and_the_session_stays_on_the_replacement() {
    let upstream = start(vec![("limited", reply(|_, _| limited())), ("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "limited"), ("openai-oauth", "ready")], "");
    for _ in 0..2 {
        let (status, _, _) = call(
            &gateway,
            "/v1/responses",
            json!({"model":"gpt-5.4","prompt_cache_key":"session-1","input":"question"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(upstream.calls(), ["limited", "ready", "ready"]);
}

#[tokio::test]
async fn a_spent_quota_without_a_reset_time_cools_the_account_for_half_an_hour() {
    let upstream = start(vec![("quota-unknown", reply(|_, _| status(429, usage_limit(false))))]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "quota-unknown")], "");
    let (status, _, _) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let (status, headers, _) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.5","input":"question"})).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let retry_after: u64 = headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1700..=1801).contains(&retry_after), "{retry_after}");
    assert_eq!(upstream.calls().len(), 1);
}

#[tokio::test]
async fn an_account_out_of_credit_fails_over_and_cools_for_every_model() {
    let unpaid = || status(402, json!({"error":{"type":"billing_error","message":"Your credit balance is too low."}}));
    let upstream = start(vec![("a-unpaid", reply(move |_, _| unpaid())), ("ready", chatgpt())]).await;
    let accounts = [("openai-oauth", "a-unpaid"), ("openai-oauth", "ready")];
    let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\n");
    for model in ["gpt-5.4", "gpt-5.5"] {
        let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":model,"input":"question"})).await;
        assert_eq!(status, StatusCode::OK, "{text}");
    }
    assert_eq!(upstream.calls(), ["a-unpaid", "ready", "ready"]);
}

#[tokio::test]
async fn a_denied_claude_subscription_fails_over_and_cools_every_model_for_half_an_hour() {
    let denied = reply(|_, _| {
        status(
            403,
            json!({"type":"error","error":{"type":"permission_error",
                "message":"OAuth authentication is currently not allowed for this organization."}}),
        )
    });
    let upstream = start(vec![("a-denied", denied), ("ready", reply(|_, body| claude_hello(&body)))]).await;
    let accounts = [("anthropic-oauth", "a-denied"), ("anthropic-oauth", "ready")];
    let (pool, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\n");
    let body = |model: &str| json!({"model":model,"max_tokens":16,"messages":[{"role":"user","content":"question"}]});
    for model in ["claude-sonnet-4-6", "claude-opus-4-6"] {
        let (code, _, text) = call(&pool, "/v1/messages", body(model)).await;
        assert_eq!(code, StatusCode::OK, "{text}");
    }
    assert_eq!(upstream.calls(), ["a-denied", "ready", "ready"]);

    let (single, _dir) = gateway(&upstream, &[("anthropic-oauth", "a-denied")], "");
    let (code, _, text) = call(&single, "/v1/messages", body("claude-sonnet-4-6")).await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    assert!(text.contains("OAuth authentication is currently not allowed"), "{text}");
    let (code, headers, _) = call(&single, "/v1/messages", body("claude-opus-4-6")).await;
    assert_eq!(code, StatusCode::TOO_MANY_REQUESTS);
    let retry_after: u64 = headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1700..=1801).contains(&retry_after), "{retry_after}");
    assert_eq!(upstream.calls(), ["a-denied", "ready", "ready", "a-denied"]);
}

#[tokio::test]
async fn a_codex_review_joins_the_account_of_the_thread_it_reviews() {
    // The first account refuses only the thread's model, so the thread moves to the second.
    let picky = reply(|_, body| if body["model"] == "gpt-5.4" { limited() } else { responses_hello(&body) });
    let upstream = start(vec![("a-picky", picky), ("ready", chatgpt())]).await;
    let accounts = [("openai-oauth", "a-picky"), ("openai-oauth", "ready")];
    let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\n");
    let ask = |session: &str, review: bool| {
        let mut builder = request("/v1/responses").header("session_id", session);
        if review {
            builder = builder.header("x-openai-subagent", "guardian").header("x-codex-parent-thread-id", "thread");
        }
        let model = if review || session == "other" { "codex-auto-review" } else { "gpt-5.4" };
        builder.body(axum::body::Body::from(json!({"model":model,"input":"question"}).to_string())).unwrap()
    };
    for (session, review) in [("thread", false), ("review", true), ("other", false)] {
        let (status, _, text) = send(&gateway, ask(session, review)).await;
        assert_eq!(status, StatusCode::OK, "{text}");
    }
    // An unrelated request for the review model still fills the first account.
    assert_eq!(upstream.calls(), ["a-picky", "ready", "ready", "a-picky"]);
}

#[tokio::test]
async fn a_fast_mode_refusal_fails_the_request_without_cooling_any_account() {
    let standard_only = || {
        reply(|_, body| {
            if body["speed"] == "fast" {
                status(
                    429,
                    json!({"type":"error","error":{"type":"rate_limit_error","message":"Usage credits are required for fast mode."}}),
                )
            } else {
                claude_hello(&body)
            }
        })
    };
    let upstream = start(vec![("standard-one", standard_only()), ("standard-two", standard_only())]).await;
    let body = |speed: &str| json!({"model":"claude-opus-5-5","max_tokens":16,"speed":speed,"messages":[{"role":"user","content":"question"}]});
    // Another account would refuse it too, so only one is asked.
    let (pool, _dir) =
        gateway(&upstream, &[("anthropic-oauth", "standard-one"), ("anthropic-oauth", "standard-two")], "");
    let (status, _, text) = call(&pool, "/v1/messages", body("fast")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(text.contains("fast mode"), "{text}");
    assert_eq!(upstream.calls().len(), 1);
    // The account still serves standard requests.
    let (single, _dir) = gateway(&upstream, &[("anthropic-oauth", "standard-one")], "");
    let (status, _, _) = call(&single, "/v1/messages", body("fast")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let (status, _, _) = call(&single, "/v1/messages", body("standard")).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn exhausted_subscription_quota_cools_down_every_model_on_the_account() {
    let upstream = start(vec![("quota", reply(|_, _| status(429, usage_limit(true)))), ("ready", chatgpt())]).await;
    let (failover, _dir) = gateway(&upstream, &[("openai-oauth", "quota"), ("openai-oauth", "ready")], "");
    for model in ["gpt-5.4", "gpt-5.5", "gpt-5.6-sol"] {
        let (status, _, _) = call(&failover, "/v1/responses", json!({"model":model,"input":"question"})).await;
        assert_eq!(status, StatusCode::OK);
    }
    let tokens = upstream.calls();
    assert_eq!(tokens.iter().filter(|token| *token == "quota").count(), 1, "{tokens:?}");
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "quota")], "");
    call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    let (status, headers, _) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.5","input":"question"})).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let retry_after: u64 = headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((7100..=7201).contains(&retry_after), "{retry_after}");
}

#[tokio::test]
async fn a_wait_of_hours_tells_clients_not_to_retry() {
    let upstream = start(vec![("quota", reply(|_, _| status(429, usage_limit(true))))]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "quota")], "");
    let body = json!({"model":"gpt-5.4","input":"question"});
    let (status, headers, _) = call(&gateway, "/v1/responses", body.clone()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(headers["x-should-retry"], "false");
    let (status, headers, _) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(headers["retry-after"].to_str().unwrap().parse::<u64>().unwrap() > 7000);
    assert_eq!(headers["x-should-retry"], "false");
}

#[tokio::test]
async fn a_usage_limit_in_the_stream_cools_the_whole_account_until_its_reset() {
    // Named to sort first, so the first request tries it.
    let in_stream = reply(|_, _| sse(&[json!({"type":"error","error":usage_limit(true)["error"]})]));
    let upstream = start(vec![("quota-in-stream", in_stream), ("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "quota-in-stream"), ("openai-oauth", "ready")], "");
    for model in ["gpt-5.4", "gpt-5.4", "gpt-5.5"] {
        let (status, _, text) =
            call(&gateway, "/v1/responses", json!({"model":model,"input":"question","stream":true})).await;
        assert_eq!(status, StatusCode::OK, "{text}");
    }
    assert_eq!(upstream.calls(), ["quota-in-stream", "ready", "ready", "ready"]);
}

#[tokio::test]
async fn api_keys_are_used_only_after_subscriptions_fail() {
    let upstream = start(vec![("ready", chatgpt()), ("limited", reply(|_, _| limited())), ("sk-key", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-api", "sk-key"), ("openai-oauth", "ready")], "");
    for _ in 0..3 {
        let (status, _, _) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
        assert_eq!(status, StatusCode::OK);
    }
    let (gateway, _dir) = common::gateway(&upstream, &[("openai-api", "sk-key"), ("openai-oauth", "limited")], "");
    let (status, _, _) = call(
        &gateway,
        "/v1/responses",
        json!({"model":"gpt-5.4","input":"question","temperature":0.5,"max_output_tokens":64}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(upstream.calls(), ["ready", "ready", "ready", "limited", "sk-key"]);
    // The API key request keeps public API fields and carries no ChatGPT client identity.
    let last = upstream.received().pop().unwrap();
    assert!(last.headers.get("originator").is_none() && last.headers.get("chatgpt-account-id").is_none());
    assert_eq!(last.body["temperature"], 0.5);
    assert_eq!(last.body["max_output_tokens"], 64);
    assert!(last.body["tools"].is_null());
}

#[tokio::test]
async fn a_session_returns_to_its_subscription_after_the_cooldown() {
    // The first rate limit without a reset time cools the subscription for one second.
    let flaky =
        reply(
            |count, body| {
                if count == 0 { status(429, json!({"error":{"message":"slow down"}})) } else { responses_hello(&body) }
            },
        );
    let upstream = start(vec![("flaky", flaky), ("sk-key", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "flaky"), ("openai-api", "sk-key")], "");
    let body = json!({"model":"gpt-5.4","prompt_cache_key":"session-1","input":"question"});
    let (status, _, _) = call(&gateway, "/v1/responses", body.clone()).await;
    assert_eq!(status, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (status, _, _) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(upstream.calls(), ["flaky", "sk-key", "flaky"]);
}

#[tokio::test]
async fn a_success_sent_before_a_rate_limit_does_not_end_the_cooldown() {
    // The first request answers late; the second is rate limited while the first is still running.
    let slow = handle(|count, body| async move {
        if count == 0 {
            tokio::time::sleep(Duration::from_millis(400)).await;
            responses_hello(&body)
        } else {
            limited()
        }
    });
    let upstream = start(vec![("slow", slow)]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "slow")], "");
    let body = json!({"model":"gpt-5.4","input":"question"});
    let early = tokio::spawn({
        let (gateway, body) = (gateway.clone(), body.clone());
        async move { call(&gateway, "/v1/responses", body).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (status, _, _) = call(&gateway, "/v1/responses", body.clone()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(early.await.unwrap().0, StatusCode::OK);
    // The account is still cooling down, so the proxy answers without contacting the upstream.
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(text.contains("cooling down"), "{text}");
    assert_eq!(upstream.calls().len(), 2);
}

#[tokio::test]
async fn refusing_subscriptions_still_leave_the_api_key_a_turn() {
    let upstream = start(vec![
        ("one", reply(|_, _| limited())),
        ("two", reply(|_, _| limited())),
        ("three", reply(|_, _| limited())),
        ("sk-key", reply(|_, _| api_text("from the key"))),
    ])
    .await;
    let accounts =
        [("openai-oauth", "one"), ("openai-oauth", "two"), ("openai-oauth", "three"), ("openai-api", "sk-key")];
    let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\n");
    let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(upstream.calls(), ["one", "three", "two", "sk-key"]);
}

#[tokio::test]
async fn max_attempts_bounds_each_tier() {
    let upstream = start(vec![
        ("one", reply(|_, _| limited())),
        ("two", reply(|_, _| limited())),
        ("sk-key", reply(|_, _| api_text("from the key"))),
    ])
    .await;
    let accounts = [("openai-oauth", "one"), ("openai-oauth", "two"), ("openai-api", "sk-key")];
    let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\nmax-attempts = 1\n");
    let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(upstream.calls(), ["one", "sk-key"]);
}

#[tokio::test]
async fn an_account_that_starts_cooling_during_a_request_is_skipped() {
    let upstream = start(vec![
        ("slow", after(Duration::from_millis(300), |_, _| limited())),
        ("fast", reply(|_, _| limited())),
        ("sk-key", reply(|_, _| api_text("from the key"))),
    ])
    .await;
    let accounts = [("openai-oauth", "slow"), ("openai-oauth", "fast"), ("openai-api", "sk-key")];
    let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"round-robin\"\n");
    let body = json!({"model":"gpt-5.4","input":"question"});
    // The first request ranks `slow` before `fast`. While `slow` answers, a second request finds `fast` limited.
    let first = tokio::spawn({
        let (gateway, body) = (gateway.clone(), body.clone());
        async move { call(&gateway, "/v1/responses", body).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (status, _, _) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first.await.unwrap().0, StatusCode::OK);
    let calls = upstream.calls();
    assert_eq!(calls.iter().filter(|token| *token == "fast").count(), 1, "{calls:?}");
}

#[tokio::test]
async fn a_failure_after_output_steers_later_requests_away() {
    let late_quota = || {
        sse(&[
            json!({"type":"response.created","response":{"id":"resp-0"}}),
            json!({"type":"response.output_text.delta","output_index":0,"delta":"partial"}),
            json!({"type":"error","error":{"type":"usage_limit_reached","message":"The usage limit has been reached","resets_in_seconds":7200}}),
        ])
    };
    let upstream =
        start(vec![("a-late", reply(move |_, _| late_quota())), ("b-ready", reply(|_, _| responses_text("hello")))])
            .await;
    let accounts = [("openai-oauth", "a-late"), ("openai-oauth", "b-ready")];
    let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\n");
    let body = json!({"model":"gpt-5.4","input":"question","stream":true});
    let (status, _, text) = call(&gateway, "/v1/responses", body.clone()).await;
    // The client already has output, so the error is relayed rather than replayed elsewhere.
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("partial") && text.contains("usage limit"), "{text}");
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("hello"), "{text}");
    assert_eq!(upstream.calls(), ["a-late", "b-ready"]);
}

#[tokio::test]
async fn the_only_account_is_retried_once_and_not_cooled_after_a_server_error() {
    let upstream = start(vec![(
        "only",
        reply(|count, _| {
            if count % 2 == 0 {
                status(503, json!({"error":{"message":"upstream connect error"}}))
            } else {
                responses_text("hello")
            }
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "only")], "");
    let body = json!({"model":"gpt-5.4","input":"question"});
    let (status, _, text) = call(&gateway, "/v1/responses", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    // The next server error is not answered from a cooldown.
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(upstream.calls().len(), 4);
}

#[tokio::test]
async fn a_side_request_server_error_fails_over_without_cooling_the_account() {
    let answer = |down: bool| {
        reply(move |_, body| match body.get("query") {
            Some(_) if down => status(500, json!({"error":{"message":"search backend unavailable"}})),
            Some(_) => status(200, json!({"results":[]})),
            None => responses_text("hello"),
        })
    };
    let upstream = start(vec![("a-search-down", answer(true)), ("b-ready", answer(false))]).await;
    let accounts = [("openai-oauth", "a-search-down"), ("openai-oauth", "b-ready")];
    let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\n");
    let (status, _, text) = call(&gateway, "/v1/alpha/search", json!({"model":"gpt-5.4","query":"docs"})).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    // Search failing says nothing about generating, so the first account still answers.
    let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(upstream.calls(), ["a-search-down", "b-ready", "a-search-down"]);
}

#[tokio::test]
async fn invalid_upstream_json_is_a_bad_gateway() {
    let upstream = start(vec![(
        "sk-key",
        reply(|_, _| {
            axum::response::IntoResponse::into_response(([("content-type", "application/json")], "{\"id\": not json"))
        }),
    )])
    .await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-api", "sk-key")], "");
    let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{text}");
    assert!(text.contains("invalid JSON"), "{text}");
    let (status, _, _) = call(&gateway, "/v1/responses", json!("not an object")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn equal_accounts_share_concurrent_requests() {
    // The first request is held upstream until the test releases it. Every other one answers at once.
    let (held, release) = (Arc::new(AtomicBool::new(false)), Arc::new(tokio::sync::Notify::new()));
    let handler = {
        let release = release.clone();
        handle(move |_, body| {
            let first = !held.swap(true, Ordering::SeqCst);
            let release = release.clone();
            async move {
                if first {
                    release.notified().await;
                }
                responses_hello(&body)
            }
        })
    };
    let upstream = start(vec![("a", handler.clone()), ("b", handler)]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "a"), ("openai-oauth", "b")], "");
    let long = tokio::spawn({
        let gateway = gateway.clone();
        async move { call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"long","stream":true})).await }
    });
    while upstream.calls().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let busy = upstream.calls()[0].clone();
    let short = json!({"model":"gpt-5.4","input":"short","stream":false});
    for _ in 0..4 {
        assert_eq!(call(&gateway, "/v1/responses", short.clone()).await.0, StatusCode::OK);
    }
    // While one account has a request in flight, the other takes every new one.
    let calls = upstream.calls();
    assert!(calls[1..].iter().all(|token| *token != busy), "{calls:?}");
    release.notify_one();
    let (status, _, text) = long.await.unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("hello"), "{text}");
    // Once its stream has ended, the account counts as free again, and the two take turns.
    for _ in 0..2 {
        assert_eq!(call(&gateway, "/v1/responses", short.clone()).await.0, StatusCode::OK);
    }
    let calls = upstream.calls();
    assert_ne!(calls[5], calls[6], "{calls:?}");
}

#[tokio::test]
async fn responses_from_replaced_accounts_do_not_publish_usage_or_cooldowns() {
    for fails in [false, true] {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let handler = {
            let (started, release) = (started.clone(), release.clone());
            handle(move |_, body| {
                let (started, release) = (started.clone(), release.clone());
                async move {
                    started.notify_one();
                    release.notified().await;
                    let mut response = if fails { limited() } else { responses_hello(&body) };
                    for (name, value) in [
                        ("x-codex-primary-used-percent", "100"),
                        ("x-codex-primary-window-minutes", "300"),
                        ("x-codex-primary-reset-after-seconds", "7200"),
                    ] {
                        response.headers_mut().insert(name, value.parse().unwrap());
                    }
                    response
                }
            })
        };
        let upstream = start(vec![("old", handler), ("ready", chatgpt())]).await;
        let (gateway, dir) = gateway(&upstream, &[("openai-oauth", "old")], "");
        let pending = tokio::spawn({
            let gateway = gateway.clone();
            async move { call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"old"})).await }
        });
        tokio::time::timeout(Duration::from_secs(5), started.notified()).await.unwrap();
        let store = common::store(&dir);
        store.remove("old").unwrap();
        gateway.reload().await.unwrap();
        store.insert("openai-oauth", common::credentials("ready"), Some("old")).unwrap();
        gateway.reload().await.unwrap();
        release.notify_one();
        let (status, _, text) = tokio::time::timeout(Duration::from_secs(5), pending).await.unwrap().unwrap();
        assert_eq!(status, if fails { StatusCode::TOO_MANY_REQUESTS } else { StatusCode::OK }, "{text}");
        assert!(gateway.usage("old").is_none());
        let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"new"})).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(upstream.calls(), ["old", "ready"]);
    }
}

#[tokio::test]
async fn usage_polls_from_replaced_accounts_are_discarded() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let routes = axum::Router::new()
        .route(
            "/wham/usage",
            axum::routing::get({
                let (started, release) = (started.clone(), release.clone());
                move || {
                    let (started, release) = (started.clone(), release.clone());
                    async move {
                        started.notify_one();
                        release.notified().await;
                        axum::Json(json!({
                            "rate_limit":{"allowed":false,"limit_reached":true,"primary_window":{
                                "used_percent":100,"limit_window_seconds":18000,"reset_after_seconds":7200
                            }}
                        }))
                    }
                }
            }),
        )
        .route("/wham/rate-limit-reset-credits", axum::routing::get(|| async { axum::Json(json!({"credits":[]})) }));
    let upstream = common::start_with(vec![("ready", chatgpt())], routes).await;
    let (gateway, dir) = gateway(&upstream, &[("openai-oauth", "old")], "");
    let pending = tokio::spawn({
        let gateway = gateway.clone();
        async move { gateway.read_usage(Duration::ZERO).await }
    });
    tokio::time::timeout(Duration::from_secs(5), started.notified()).await.unwrap();
    let store = common::store(&dir);
    store.remove("old").unwrap();
    gateway.reload().await.unwrap();
    store.insert("openai-oauth", common::credentials("ready"), Some("old")).unwrap();
    gateway.reload().await.unwrap();
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), pending).await.unwrap().unwrap();
    assert!(gateway.usage("old").is_none());
    let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"new"})).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(upstream.calls(), ["ready"]);
}
