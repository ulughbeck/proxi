//! Request fixes for the ChatGPT Codex backend: orphan tool outputs, the hosted image tool, and token limits.

mod common;

use axum::http::StatusCode;
use common::{call, chatgpt, gateway, reply, sse, start};
use serde_json::{Value, json};

async fn sent(body: Value) -> Value {
    let upstream = start(vec![("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    upstream.received()[0].body.clone()
}

fn has_image_tool(body: &Value) -> bool {
    body["tools"].as_array().into_iter().flatten().any(|tool| tool["type"] == "image_generation")
}

#[tokio::test]
async fn a_tool_output_with_no_call_becomes_a_user_message() {
    let body = sent(json!({"model":"gpt-5.4","input":[
        {"type":"function_call_output","name":"companion_page","output":"page context"},
        {"type":"custom_tool_call_output","output":[{"type":"output_text","text":"seen"},
            {"type":"input_image","image_url":"data:image/png;base64,AAAA"}]},
        {"type":"function_call","call_id":"call_1","name":"lookup","arguments":"{}"},
        {"type":"function_call_output","call_id":"call_1","output":"found"},
        {"type":"function_call_output","namespace":"codex_app","name":"create_thread","output":"ok"},
    ]}))
    .await;
    let input = body["input"].as_array().unwrap();
    assert_eq!(input[0]["type"], "message");
    assert_eq!(input[0]["role"], "user");
    assert_eq!(input[0]["content"][0]["text"], "Tool output from companion_page:\npage context");
    assert_eq!(input[1]["content"][0]["text"], "Tool output from tool:\nseen");
    assert_eq!(input[1]["content"][1]["type"], "input_image");
    // A paired output and Codex Desktop's delegation output stay as they are.
    assert_eq!(input[3], json!({"type":"function_call_output","call_id":"call_1","output":"found"}));
    assert_eq!(input[4]["type"], "function_call_output");
}

#[tokio::test]
async fn an_output_with_no_id_takes_the_id_of_the_call_before_it() {
    let body = sent(json!({"model":"gpt-5.4","input":[
        {"type":"function_call","call_id":"call_9","name":"lookup","arguments":"{}"},
        {"type":"function_call_output","name":"lookup","output":"found"},
    ]}))
    .await;
    assert_eq!(body["input"][1]["type"], "function_call_output");
    assert_eq!(body["input"][1]["call_id"], "call_9");
}

#[tokio::test]
async fn a_translated_request_turns_an_orphan_output_into_user_text() {
    let upstream = start(vec![("ready", common::claude())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready")], "");
    let body = json!({"model":"claude-sonnet-4-6","input":[
        {"type":"function_call_output","name":"companion_page","output":"page context"},
        {"role":"user","content":"hi"},
    ]});
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let text = upstream.received()[0].body.to_string();
    assert!(text.contains("Tool output from companion_page"), "{text}");
    assert!(!text.contains("tool_result"), "{text}");
}

#[tokio::test]
async fn the_image_tool_goes_in_on_a_standard_request_and_stays_out_where_the_backend_refuses_it() {
    assert!(has_image_tool(&sent(json!({"model":"gpt-5.4","input":"draw"})).await));
    // A Lite model without a reasoning effort still gets it.
    assert!(has_image_tool(&sent(json!({"model":"gpt-6","input":"draw"})).await));
    // A Lite model with one does not.
    assert!(!has_image_tool(&sent(json!({"model":"gpt-6","input":"draw","reasoning":{"effort":"high"}})).await));
    assert!(!has_image_tool(
        &sent(json!({"model":"gpt-6","input":[{"type":"configuration_update","reasoning":{"effort":"low"}}]})).await
    ));
    // The standard route keeps it with one.
    assert!(has_image_tool(&sent(json!({"model":"gpt-5.4","input":"draw","reasoning":{"effort":"high"}})).await));
}

#[tokio::test]
async fn complexity_is_removed_from_the_image_tool() {
    let body = sent(json!({"model":"gpt-5.4","input":"draw","tools":[
        {"type":"image_generation","complexity":"high","output_format":"png"}]}))
    .await;
    assert_eq!(body["tools"], json!([{"type":"image_generation","output_format":"png"}]));
}

#[tokio::test]
async fn max_output_tokens_reaches_the_backend_with_a_floor_of_16() {
    assert_eq!(sent(json!({"model":"gpt-5.4","input":"q","max_output_tokens":64})).await["max_output_tokens"], 64);
    assert_eq!(sent(json!({"model":"gpt-5.4","input":"q","max_output_tokens":1})).await["max_output_tokens"], 16);
    let legacy = sent(json!({"model":"gpt-5.4","input":"q","max_completion_tokens":5})).await;
    assert_eq!(legacy["max_output_tokens"], 16);
    assert!(legacy.get("max_completion_tokens").is_none());
}

#[tokio::test]
async fn an_image_generation_user_error_is_a_bad_request_for_every_account() {
    let refuse = || {
        reply(|_, _| {
            sse(&[
                json!({"type":"response.created","response":{"id":"resp-0","status":"in_progress"}}),
                json!({"type":"response.failed","response":{"id":"resp-0","status":"failed",
                    "error":{"code":"image_generation_user_error","message":"complexity is not supported"}}}),
            ])
        })
    };
    let upstream = start(vec![("a", refuse()), ("b", refuse())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "a"), ("openai-oauth", "b")], "");
    let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"draw"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert_eq!(upstream.calls().len(), 1);
}
