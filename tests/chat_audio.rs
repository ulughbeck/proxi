mod common;

use common::{call, chatgpt, gateway, start};
use serde_json::json;

#[tokio::test]
async fn a_chat_audio_part_reaches_codex_in_place() {
    let upstream = start(vec![("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let mut body = json!({"model":"gpt-6.3-astra","messages":[{"role":"user","content":[
        {"type":"text","text":"listen"},
        {"type":"input_audio","input_audio":{"data":"UklGRg==","format":"wav"}},
        {"type":"text","text":"transcribe"}
    ]}]});
    let (status, _, text) = call(&gateway, "/v1/chat/completions", body.clone()).await;
    assert!(status.is_success(), "{text}");
    let sent = &upstream.received()[0].body;
    assert_eq!(
        sent["input"][0]["content"],
        json!([
            {"type":"input_text","text":"listen"},
            {"type":"input_audio","audio_url":"data:audio/wav;base64,UklGRg=="},
            {"type":"input_text","text":"transcribe"}
        ])
    );
    body["messages"][0]["content"][1]["input_audio"]["data"] = "".into();
    let (status, _, _) = call(&gateway, "/v1/chat/completions", body).await;
    assert_eq!(status, 400);
    assert_eq!(upstream.calls().len(), 1);
}
