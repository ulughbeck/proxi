//! Gzip request bodies to Claude with `[claude] compress-requests`, and the uncompressed retry when Anthropic refuses
//! the encoding.

mod common;

use std::io::Read;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use common::{call, claude_hello, gateway, serve};
use serde_json::{Value, json};

/// The `Content-Encoding` and raw bytes of each request the upstream received.
type Received = Arc<Mutex<Vec<(Option<String>, Bytes)>>>;

/// What the upstream received, and its answers in turn, after which it says hello.
#[derive(Clone)]
struct Upstream {
    received: Received,
    answers: Arc<Vec<Response<String>>>,
}

async fn messages(State(upstream): State<Upstream>, headers: HeaderMap, body: Bytes) -> Response {
    let encoding = headers.get("content-encoding").map(|value| value.to_str().unwrap().to_string());
    let plain = if encoding.as_deref() == Some("gzip") { gunzip(&body) } else { body.to_vec() };
    let count = {
        let mut received = upstream.received.lock().unwrap();
        received.push((encoding, body));
        received.len() - 1
    };
    match upstream.answers.get(count) {
        Some(answer) => Response::builder().status(answer.status()).body(answer.body().clone().into()).unwrap(),
        None => claude_hello(&serde_json::from_slice::<Value>(&plain).unwrap()),
    }
}

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    let mut plain = Vec::new();
    flate2::read::GzDecoder::new(bytes).read_to_end(&mut plain).unwrap();
    plain
}

fn answer(code: u16, body: Value) -> Response<String> {
    Response::builder().status(code).body(body.to_string()).unwrap()
}

async fn upstream(answers: Vec<Response<String>>) -> (common::Server, Received) {
    let state = Upstream { received: Default::default(), answers: Arc::new(answers) };
    let received = state.received.clone();
    (serve(axum::Router::new().route("/v1/messages", post(messages)).with_state(state)).await, received)
}

fn question(text: &str) -> Value {
    json!({"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":text}]})
}

fn large() -> Value {
    question(&"compressible input ".repeat(400))
}

const ON: &str = "[claude]\ncompress-requests = true\n";

#[tokio::test]
async fn a_large_body_is_gzipped_only_when_enabled() {
    for (config, body, compressed) in [(ON, large(), true), ("", large(), false), (ON, question("short"), false)] {
        let (server, received) = upstream(vec![]).await;
        let (gateway, _dir) = gateway(&server, &[("anthropic-api", "sk-ant-key")], config);
        let (code, _, text) = call(&gateway, "/v1/messages", body.clone()).await;
        assert_eq!(code, StatusCode::OK, "{text}");
        let received = received.lock().unwrap().clone();
        assert_eq!(received.len(), 1);
        let (encoding, wire) = &received[0];
        assert_eq!(encoding.as_deref(), compressed.then_some("gzip"));
        let plain = if compressed { gunzip(wire) } else { wire.to_vec() };
        let sent: Value = serde_json::from_slice(&plain).unwrap();
        assert_eq!(sent["messages"][0]["content"][0]["text"], body["messages"][0]["content"]);
    }
}

#[tokio::test]
async fn a_refused_encoding_is_sent_again_uncompressed_once() {
    let unsupported = json!({"type":"error","error":{"type":"invalid_request_error","message":"Content-Encoding br or dcb is not accepted."}});
    let encoding = json!({"type":"error","error":{"type":"invalid_request_error","message":"Unsupported Content-Encoding \"gzip\""}});
    let plain = Response::builder().status(400).body("unsupported content-encoding: gzip".to_string()).unwrap();
    for refusal in [answer(415, unsupported), answer(400, encoding), plain] {
        let (server, received) = upstream(vec![refusal]).await;
        let (gateway, _dir) = gateway(&server, &[("anthropic-api", "sk-ant-key")], ON);
        let (code, _, text) = call(&gateway, "/v1/messages", large()).await;
        assert_eq!(code, StatusCode::OK, "{text}");
        let received = received.lock().unwrap().clone();
        assert_eq!(received.len(), 2);
        assert_eq!(received[0].0.as_deref(), Some("gzip"));
        assert_eq!(received[1].0, None);
        assert_eq!(gunzip(&received[0].1), received[1].1.to_vec());
    }
    // A second refusal of the plain body reaches the client.
    let refusal = || answer(415, json!({"type":"error","error":{"type":"invalid_request_error","message":"no"}}));
    let (server, received) = upstream(vec![refusal(), refusal()]).await;
    let (gateway, _dir) = gateway(&server, &[("anthropic-api", "sk-ant-key")], ON);
    let (code, _, text) = call(&gateway, "/v1/messages", large()).await;
    assert_eq!(code, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{text}");
    assert_eq!(received.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn another_bad_request_is_not_uploaded_twice() {
    let invalid = json!({"type":"error","error":{"type":"invalid_request_error","message":"Tool parameter 'content-encoding' is not supported"}});
    let (server, received) = upstream(vec![answer(400, invalid)]).await;
    let (gateway, _dir) = gateway(&server, &[("anthropic-api", "sk-ant-key")], ON);
    let (code, _, text) = call(&gateway, "/v1/messages", large()).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains("content-encoding"), "{text}");
    let received = received.lock().unwrap().clone();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].0.as_deref(), Some("gzip"));
}
