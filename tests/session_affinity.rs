mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use common::{call, chatgpt, gateway, handle, reply, request, responses_hello, send, start, status};
use serde_json::json;

#[tokio::test]
async fn overlapping_first_turns_reserve_one_account_before_output() {
    let held = Arc::new(AtomicBool::new(false));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let handler = {
        let (started, release) = (started.clone(), release.clone());
        handle(move |_, body| {
            let first = !held.swap(true, Ordering::SeqCst);
            let (started, release) = (started.clone(), release.clone());
            async move {
                if first {
                    started.notify_one();
                    release.notified().await;
                }
                responses_hello(&body)
            }
        })
    };
    let upstream = start(vec![("a", handler.clone()), ("b", handler)]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "a"), ("openai-oauth", "b")], "");
    let body = json!({"model":"gpt-5.4","input":"question","prompt_cache_key":"same-thread"});
    let first = tokio::spawn({
        let (gateway, body) = (gateway.clone(), body.clone());
        async move { call(&gateway, "/v1/responses", body).await }
    });
    tokio::time::timeout(Duration::from_secs(5), started.notified()).await.unwrap();
    let second = tokio::time::timeout(Duration::from_secs(5), call(&gateway, "/v1/responses", body)).await.unwrap();
    release.notify_one();
    let first = first.await.unwrap();
    assert_eq!(first.0, StatusCode::OK, "{}", first.2);
    assert_eq!(second.0, StatusCode::OK, "{}", second.2);
    let calls = upstream.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1], "overlapping turns split the cache: {calls:?}");
}

#[tokio::test]
async fn an_old_success_does_not_undo_a_session_failover() {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let slow = {
        let (started, release) = (started.clone(), release.clone());
        handle(move |count, body| {
            let (started, release) = (started.clone(), release.clone());
            async move {
                if count == 0 {
                    started.notify_one();
                    release.notified().await;
                    responses_hello(&body)
                } else {
                    status(429, json!({"error":{"message":"slow down"}}))
                }
            }
        })
    };
    let upstream = start(vec![("a", slow), ("b", chatgpt())]).await;
    let (gateway, _dir) =
        gateway(&upstream, &[("openai-oauth", "a"), ("openai-oauth", "b")], "[routing]\nstrategy = \"fill-first\"\n");
    let body = json!({"model":"gpt-5.4","input":"question","prompt_cache_key":"same-thread"});
    let first = tokio::spawn({
        let (gateway, body) = (gateway.clone(), body.clone());
        async move { call(&gateway, "/v1/responses", body).await }
    });
    tokio::time::timeout(Duration::from_secs(5), started.notified()).await.unwrap();
    assert_eq!(call(&gateway, "/v1/responses", body.clone()).await.0, StatusCode::OK);
    release.notify_one();
    assert_eq!(first.await.unwrap().0, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(call(&gateway, "/v1/responses", body).await.0, StatusCode::OK);
    assert_eq!(upstream.calls(), ["a", "a", "b", "b"]);
}

#[tokio::test]
async fn explicit_client_sessions_keep_their_account_across_turns() {
    let upstream = start(vec![("a", chatgpt()), ("b", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "a"), ("openai-oauth", "b")], "");
    for (index, header) in
        ["x-session-affinity", "x-slot-session-id", "x-conversation-id", "x-thread-id", "x-http-session-id"]
            .into_iter()
            .enumerate()
    {
        for turn in 0..2 {
            let body = json!({"model":"gpt-5.4","input":"question"});
            let req = request("/v1/responses")
                .header(header, format!("thread-{index}"))
                .header("x-client-request-id", format!("request-{turn}"))
                .body(Body::from(body.to_string()))
                .unwrap();
            assert_eq!(send(&gateway, req).await.0, StatusCode::OK);
        }
        let calls = upstream.calls();
        assert_eq!(calls[index * 2], calls[index * 2 + 1], "{header}: {calls:?}");
    }
    for (index, identity) in [
        json!({"session_id":"body-session"}),
        json!({"sessionId":"camel-session"}),
        json!({"thread_id":"body-thread"}),
        json!({"conversation":"conversation"}),
        json!({"conversation":{"id":"nested-conversation"}}),
    ]
    .into_iter()
    .enumerate()
    {
        let mut body = identity;
        body["model"] = "gpt-5.4".into();
        body["input"] = "question".into();
        for _ in 0..2 {
            assert_eq!(call(&gateway, "/v1/responses", body.clone()).await.0, StatusCode::OK);
        }
        let calls = upstream.calls();
        let offset = 10 + index * 2;
        assert_eq!(calls[offset], calls[offset + 1], "{body}: {calls:?}");
    }
}

#[tokio::test]
async fn whitespace_headers_fall_back_to_the_body_and_request_ids_are_not_sessions() {
    let upstream = start(vec![("a", reply(|_, body| responses_hello(&body))), ("b", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "a"), ("openai-oauth", "b")], "");
    for _ in 0..2 {
        let req = request("/v1/responses")
            .header("x-client-request-id", "same-request-id")
            .body(Body::from(json!({"model":"gpt-5.4","input":"question"}).to_string()))
            .unwrap();
        assert_eq!(send(&gateway, req).await.0, StatusCode::OK);
    }
    let calls = upstream.calls();
    assert_ne!(calls[0], calls[1]);
    for header in ["  ", " body-session "] {
        let req = request("/v1/responses")
            .header("x-session-affinity", header)
            .body(Body::from(json!({"model":"gpt-5.4","input":"question","session_id":"body-session"}).to_string()))
            .unwrap();
        assert_eq!(send(&gateway, req).await.0, StatusCode::OK);
    }
    let calls = upstream.calls();
    assert_eq!(calls[2], calls[3]);
}

#[tokio::test]
async fn native_websockets_and_http_share_the_same_session_binding() {
    use axum::extract::ws::{Message, WebSocketUpgrade};
    use axum::http::HeaderMap;

    let tokens = Arc::new(std::sync::Mutex::new(Vec::new()));
    let routes = axum::Router::new().route(
        "/responses",
        axum::routing::get({
            let tokens = tokens.clone();
            move |headers: HeaderMap, ws: WebSocketUpgrade| {
                let token = headers["authorization"].to_str().unwrap().trim_start_matches("Bearer ").to_owned();
                let tokens = tokens.clone();
                async move {
                    ws.on_upgrade(move |mut socket| async move {
                        if let Some(Ok(Message::Text(_))) = socket.recv().await {
                            tokens.lock().unwrap().push(token);
                            socket.send(Message::Text(json!({"type":"echo"}).to_string().into())).await.unwrap();
                            let _ = socket.recv().await;
                        }
                    })
                }
            }
        }),
    );
    let upstream = common::start_with(vec![("a", chatgpt()), ("b", chatgpt())], routes).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "a"), ("openai-oauth", "b")], "");
    let proxy = common::serve(gateway.router()).await;
    let (mut first, mut second) = tokio::join!(common::connect(&proxy), common::connect(&proxy));
    let body =
        json!({"type":"response.create","model":"gpt-5.4","input":"question","prompt_cache_key":"shared-transport"});
    tokio::join!(common::send_event(&mut first, body.clone()), common::send_event(&mut second, body));
    let (one, two) = tokio::join!(common::next_event(&mut first), common::next_event(&mut second));
    assert_eq!(one["type"], "echo");
    assert_eq!(two["type"], "echo");
    let socket_tokens = tokens.lock().unwrap().clone();
    assert_eq!(socket_tokens.len(), 2);
    assert_eq!(socket_tokens[0], socket_tokens[1]);
    assert_eq!(
        call(
            &gateway,
            "/v1/responses",
            json!({"model":"gpt-5.4","input":"question","prompt_cache_key":"shared-transport"})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(upstream.calls(), [socket_tokens[0].clone()]);
}
