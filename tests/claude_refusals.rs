//! Claude policy refusals: a fault of the request, so no cooldown and no other account.

mod common;

use axum::http::StatusCode;
use common::{call, claude, gateway, reply, sse, start, status};
use serde_json::{Value, json};

fn details() -> Value {
    json!({"type":"refusal","category":"cyber","explanation":"This request was blocked."})
}

#[tokio::test]
async fn a_buffered_policy_refusal_is_a_400_that_neither_cools_nor_fails_over() {
    let refusing = reply(|_, body| {
        status(
            200,
            json!({"id":"msg-1","type":"message","role":"assistant","model":body["model"],"content":[],
                "stop_reason":"refusal","stop_details":details(),"usage":{"input_tokens":5,"output_tokens":0}}),
        )
    });
    let upstream = start(vec![("sk-ant-first", refusing), ("sk-ant-second", claude())]).await;
    let accounts = [("anthropic-api", "sk-ant-first"), ("anthropic-api", "sk-ant-second")];
    let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\n");
    for _ in 0..2 {
        let body =
            json!({"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"question"}]});
        let (code, _, text) = call(&gateway, "/v1/messages", body).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{text}");
        assert!(text.contains("claude refusal (cyber)"), "{text}");
    }
    assert_eq!(upstream.calls(), ["sk-ant-first", "sk-ant-first"]);
}

#[tokio::test]
async fn a_streamed_policy_refusal_ends_the_stream_without_cooling_the_account() {
    let refusing = reply(|_, body| {
        sse(&[
            json!({"type":"message_start","message":{"id":"msg-1","model":body["model"],"usage":{"input_tokens":5,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":details()},"usage":{"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ])
    });
    let upstream = start(vec![("sk-ant-first", refusing), ("sk-ant-second", claude())]).await;
    let accounts = [("anthropic-api", "sk-ant-first"), ("anthropic-api", "sk-ant-second")];
    let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\n");
    for _ in 0..2 {
        let body = json!({"model":"claude-sonnet-4-6","max_tokens":16,"stream":true,
            "messages":[{"role":"user","content":"question"}]});
        let (_, _, text) = call(&gateway, "/v1/messages", body).await;
        assert!(text.contains("partial"), "{text}");
    }
    assert_eq!(upstream.calls(), ["sk-ant-first", "sk-ant-first"]);
}
