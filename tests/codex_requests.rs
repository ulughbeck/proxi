//! Request fixes for the ChatGPT Codex backend: orphan tool outputs, the hosted image tool, token limits, and inline
//! audio.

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

/// The values of every `name` line a request carried, in order.
fn lines(headers: &axum::http::HeaderMap, name: &str) -> Vec<String> {
    headers.get_all(name).iter().map(|value| value.to_str().unwrap().to_string()).collect()
}

#[tokio::test]
async fn repeated_codex_exclude_headers_reach_the_backend_trimmed_and_nonblank() {
    let upstream = start(vec![("ready", chatgpt()), ("plan", chatgpt())]).await;
    for provider in ["openai-oauth", "openai-siwc"] {
        let token = if provider == "openai-oauth" { "ready" } else { "plan" };
        let (gateway, _dir) = gateway(&upstream, &[(provider, token)], "");
        let request = common::request("/v1/responses")
            .header("x-codex-exclude", " reasoning ")
            .header("X-Codex-Exclude", "")
            .header("x-codex-exclude", "web_search")
            .header("x-codex-exclude-stream-fields", "obfuscation")
            .header("x-codex-exclude-stream-fields", "logprobs")
            .body(axum::body::Body::from(json!({"model":"gpt-5.4","input":"hi"}).to_string()))
            .unwrap();
        let (status, _, text) = common::send(&gateway, request).await;
        assert_eq!(status, StatusCode::OK, "{provider}: {text}");
    }
    let received = upstream.received();
    assert_eq!(lines(&received[0].headers, "x-codex-exclude"), ["reasoning", "web_search"]);
    assert_eq!(lines(&received[0].headers, "x-codex-exclude-stream-fields"), ["obfuscation", "logprobs"]);
    // Sign in with ChatGPT carries no Codex client's headers.
    assert!(lines(&received[1].headers, "x-codex-exclude").is_empty());
    assert!(lines(&received[1].headers, "x-codex-exclude-stream-fields").is_empty());
}

#[tokio::test]
async fn repeated_codex_exclude_headers_reach_the_backend_over_a_websocket() {
    use axum::extract::ws::{Message, WebSocketUpgrade};
    type Seen = std::sync::Arc<std::sync::Mutex<Option<axum::http::HeaderMap>>>;
    let seen = Seen::default();
    let route = axum::routing::get({
        let seen = seen.clone();
        move |headers: axum::http::HeaderMap, ws: WebSocketUpgrade| async move {
            *seen.lock().unwrap() = Some(headers.clone());
            ws.on_upgrade(|mut socket| async move {
                while let Some(Ok(Message::Text(_))) = socket.recv().await {
                    let done =
                        json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[]}});
                    if socket.send(Message::Text(done.to_string().into())).await.is_err() {
                        return;
                    }
                }
            })
        }
    });
    let upstream = common::serve(axum::Router::new().route("/responses", route)).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let proxy = common::serve(gateway.router()).await;
    let mut lines_sent = wreq::header::HeaderMap::new();
    for (name, value) in [
        ("x-codex-exclude", "reasoning"),
        ("x-codex-exclude", "  "),
        ("x-codex-exclude", "web_search"),
        ("x-codex-exclude-stream-fields", "obfuscation"),
    ] {
        lines_sent.append(name, value.parse().unwrap());
    }
    let response = proxi::gateway::http_client()
        .unwrap()
        .websocket(format!("{}/v1/responses", proxy.url.replace("http://", "ws://")))
        .headers(lines_sent)
        .send()
        .await
        .unwrap();
    let mut ws = response.into_websocket().await.unwrap();
    common::send_event(&mut ws, json!({"type":"response.create","model":"gpt-5.4","input":"hi"})).await;
    common::until_done(&mut ws).await;
    let headers = seen.lock().unwrap().clone().unwrap();
    assert_eq!(lines(&headers, "x-codex-exclude"), ["reasoning", "web_search"]);
    assert_eq!(lines(&headers, "x-codex-exclude-stream-fields"), ["obfuscation"]);
}

const IMAGES: &str = "[routing]\nstrategy = \"fill-first\"\n\n[accounts.off]\norder = 1\nimage-generation = \"off\"\n\n[accounts.client]\norder = 2\nimage-generation = \"client\"\n\n[accounts.auto]\norder = 3\n";

fn asks_for_images() -> Value {
    json!({"model":"gpt-5.4","input":"draw a cat","tools":[{"type":"image_generation","output_format":"png"}],
        "tool_choice":{"type":"image_generation"}})
}

#[tokio::test]
async fn an_account_with_image_generation_off_never_offers_the_tool_and_passes_explicit_requests_on() {
    let upstream = start(vec![("off", chatgpt()), ("client", chatgpt()), ("auto", chatgpt())]).await;
    let accounts = [("openai-oauth", "off"), ("openai-oauth", "client"), ("openai-oauth", "auto")];
    let (gateway, _dir) = gateway(&upstream, &accounts, IMAGES);
    // An ordinary request goes to the first account, which adds no image tool.
    let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"hi"})).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    // A request that asks for images goes to the next account that allows them, which keeps the client's tool.
    let (status, _, text) = call(&gateway, "/v1/responses", asks_for_images()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    // Passing it over cooled nothing: the next ordinary request is the first account's again.
    let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"again"})).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let received = upstream.received();
    assert_eq!(upstream.calls(), ["off", "client", "off"]);
    assert!(!has_image_tool(&received[0].body), "{}", received[0].body);
    assert!(has_image_tool(&received[1].body), "{}", received[1].body);
    assert_eq!(received[1].body["tool_choice"]["type"], "image_generation");
    assert!(!has_image_tool(&received[2].body));
}

#[tokio::test]
async fn client_image_generation_offers_the_tool_only_when_the_request_declares_it() {
    let upstream = start(vec![("client", chatgpt()), ("auto", chatgpt())]).await;
    for token in ["client", "auto"] {
        let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", token)], IMAGES);
        let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"hi"})).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let (status, _, text) = call(&gateway, "/v1/responses", asks_for_images()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
    }
    let received = upstream.received();
    let offered: Vec<bool> = received.iter().map(|received| has_image_tool(&received.body)).collect();
    assert_eq!(offered, [false, true, true, true]);
}

#[tokio::test]
async fn with_only_image_generation_off_accounts_left_an_explicit_request_is_served_without_the_tool() {
    let upstream = start(vec![("off", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "off")], IMAGES);
    let mut body = asks_for_images();
    body["input"] =
        json!([{"type":"additional_tools","tools":[{"type":"image_generation"}]},{"role":"user","content":"hi"}]);
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent = &upstream.received()[0].body;
    assert!(!has_image_tool(sent), "{sent}");
    assert!(sent.get("tool_choice").is_none(), "{sent}");
    assert!(sent["input"].as_array().unwrap().iter().all(|item| item["type"] != "additional_tools"), "{sent}");
}

#[tokio::test]
async fn inline_audio_reaches_the_backend_as_a_data_url_in_place() {
    let body = sent(json!({"model":"gpt-5.4","input":[{"role":"user","content":[
        {"type":"input_text","text":"listen"},
        {"type":"input_audio","input_audio":{"data":"UklGRg==","format":"wav"}},
        {"type":"input_image","image_url":"data:image/png;base64,AAAA"},
        {"type":"input_audio","input_audio":{"data":"SUQz","format":"mp3"}},
        {"type":"input_audio","audio_url":"data:audio/ogg;base64,T2dn"},
        {"type":"input_audio","input_audio":{"data":"data:audio/flac;base64,ZkxhQw=="}},
    ]}]}))
    .await;
    assert_eq!(
        body["input"][0]["content"],
        json!([
            {"type":"input_text","text":"listen"},
            {"type":"input_audio","audio_url":"data:audio/wav;base64,UklGRg=="},
            {"type":"input_image","image_url":"data:image/png;base64,AAAA"},
            {"type":"input_audio","audio_url":"data:audio/mpeg;base64,SUQz"},
            {"type":"input_audio","audio_url":"data:audio/ogg;base64,T2dn"},
            {"type":"input_audio","audio_url":"data:audio/flac;base64,ZkxhQw=="},
        ])
    );
}

#[tokio::test]
async fn compaction_sends_inline_audio_as_a_data_url() {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Value::Null));
    let compact = axum::Router::new().route(
        "/responses/compact",
        axum::routing::post({
            let seen = seen.clone();
            move |axum::Json(body): axum::Json<Value>| async move {
                *seen.lock().unwrap() = body;
                axum::Json(json!({"object":"response.compaction","output":[]}))
            }
        }),
    );
    let upstream = common::start_with(vec![("ready", chatgpt())], compact).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let audio = json!({"type":"input_audio","input_audio":{"data":"UklGRg==","format":"wav"}});
    let body = json!({"model":"gpt-5.4","input":[{"role":"user","content":[audio]},
       {"type":"clock_call"},{"type":"clock_call_output"},{"type":"reasoning_deadline","deadline":"2030-01-01T00:00:00Z"}],
       "reasoning":{"experimental":{"persistent":{"deadline":"24h"}}},"tools":[{"type":"clock"}]});
    let (status, _, text) = call(&gateway, "/v1/responses/compact", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent = seen.lock().unwrap().clone();
    assert_eq!(sent["input"].as_array().unwrap().len(), 1);
    assert!(!sent.to_string().contains("persistent"));
    assert!(!sent.to_string().contains("clock"));
    assert_eq!(
        sent["input"][0]["content"][0],
        json!({"type":"input_audio","audio_url":"data:audio/wav;base64,UklGRg=="})
    );
}

#[tokio::test]
async fn incremental_collaboration_namespaces_are_renamed_and_restored_together() {
    let upstream = start(vec![("ready",reply(|_,_| {
        let item=json!({"type":"function_call","call_id":"call","name":"collaboration-optimize.send_message","arguments":"{}"});
        sse(&[json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"id":"resp","status":"completed","output":[item]}})])
    }))]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let namespace =
        |name: &str| json!({"type":"namespace","name":"collaboration","tools":[{"type":"function","name":name}]});
    let mut body = json!({"model":"gpt-5.4","stream":true,"tools":[namespace("wait")],
        "input":[{"role":"user","content":"go"},{"type":"additional_tools","tools":[namespace("send_message")]}]});
    for conflict in [false, true] {
        if conflict {
            body["tools"]
                .as_array_mut()
                .unwrap()
                .push(json!({"type":"namespace","name":"collaboration-optimize","tools":[]}));
        }
        let request = common::request("/v1/responses")
            .header("user-agent", "codex_cli_rs/0.177.1")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let (status, _, text) = common::send(&gateway, request).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let received = upstream.received().pop().unwrap().body;
        let expected = if conflict { "collaboration" } else { "collaboration-optimize" };
        assert_eq!(received["tools"][0]["name"], expected);
        assert_eq!(received["input"][1]["tools"][0]["name"], expected);
        assert_eq!(text.contains("collaboration-optimize"), conflict, "{text}");
        if !conflict {
            let frames = common::events(&text);
            assert_eq!(frames[0]["item"]["namespace"], "collaboration");
            assert_eq!(frames.last().unwrap()["response"]["output"][0]["name"], "send_message");
        }
    }
}

#[tokio::test]
async fn persistent_uses_the_models_template_and_keeps_the_sdk_deadline() {
    use axum::{Json, Router, routing::get};
    let routes=Router::new().route("/models",get(|| async {Json(json!({"models":[{
        "slug":"gpt-test-persistent","supported_reasoning_levels":[{"effort":"persistent"}],
        "model_messages":{"persistent_instructions":"Use {{ async_message_tool }}.\n\nUse update_up_next.",
          "persistent_turn_budget":{"budget_seconds":86400,"instructions":"Read clock.curr_time","deadline_template":"Due {{ deadline }}."}}
    }]}))}));
    let upstream = common::start_with(vec![("ready", chatgpt())], routes).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    assert!(gateway.refresh_models().await.is_empty());
    let settings = json!({"experimental":{"persistent":{"deadline":"24h"}}});
    let mut body = json!({"model":"gpt-test-persistent","reasoning":settings,
        "tools":[{"type":"clock"},{"type":"function","name":"clock"}],
        "input":[{"role":"user","content":"go"},{"type":"reasoning_deadline","deadline":"2030-12-21T14:10:00Z"},
            {"type":"clock_call"},{"type":"clock_call_output"},{"type":"configuration_update","reasoning":settings},
            {"role":"developer","content":"<current_time_reminder>It is 2025-01-01 10:00:00 UTC.</current_time_reminder>"},
            {"role":"user","content":"also check this"}]});
    let (status, _, text) = call(&gateway, "/v1/responses", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent = &upstream.received()[0].body;
    assert_eq!(sent["reasoning"], json!({"effort":"disabled"}));
    assert_eq!(sent["input"][3]["reasoning"], sent["reasoning"]);
    assert_eq!(sent["tools"][0]["name"], "clock");
    assert!(!sent.to_string().contains("clock_call"));
    assert!(sent["input"][0]["content"][0]["text"].as_str().unwrap().contains("progress channel"));
    assert!(sent["input"][1]["content"][0]["text"].as_str().unwrap().contains("Due 2030-12-21 14:10:00 UTC."));
    assert_eq!(sent.to_string().matches("<current_time_reminder>").count(), 1);
    assert!(!sent.to_string().contains("2025-01-01"));
    let (status, _, text) = call(&gateway, "/v1/responses/input_tokens", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(serde_json::from_str::<Value>(&text).unwrap()["input_tokens"].as_u64().unwrap() > 20);
    body["input"].as_array_mut().unwrap().push(json!({"type":"configuration_update","reasoning":{"effort":"high"}}));
    assert_eq!(call(&gateway, "/v1/responses", body.clone()).await.0, StatusCode::OK);
    assert!(!upstream.received()[1].body.to_string().contains("<persistent_mode>"));
    body["input"] = "go".into();
    for (field, value) in [
        ("tools", json!([])),
        ("reasoning", json!({"effort":"high","experimental":settings["experimental"]})),
        ("model", json!("gpt-5.4")),
    ] {
        let mut invalid = body.clone();
        invalid[field] = value;
        assert_eq!(call(&gateway, "/v1/responses", invalid).await.0, StatusCode::BAD_REQUEST);
    }
    assert_eq!(upstream.calls().len(), 2);
}

#[tokio::test]
async fn an_openai_api_key_gets_inline_audio_as_a_data_url() {
    let upstream = start(vec![("sk-key", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-api", "sk-key")], "");
    let audio = json!({"type":"input_audio","input_audio":{"data":"UklGRg==","format":"wav"}});
    let body = json!({"model":"gpt-5.4","input":[{"role":"user","content":[audio]}]});
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(
        upstream.received()[0].body["input"][0]["content"][0],
        json!({"type":"input_audio","audio_url":"data:audio/wav;base64,UklGRg=="})
    );
}
