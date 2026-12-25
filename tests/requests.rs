//! What reaches the upstream for each client API and account kind, and what comes back.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use common::{
    call, chatgpt, claude, claude_block, credentials, gateway, reply, request, responses_hello, responses_hello_events,
    send, split, sse_body, start, start_with, status,
};
use proxi::auth::{Credentials, Store};
use proxi::ir::Upstream;
use proxi::providers::{OpenAiOAuth, Provider, Registry};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};

const CLIENT_KEY: &str = "[keys]\nprimary = \"client-key\"\n";

#[tokio::test]
async fn native_responses_preserve_fields_and_never_forward_the_client_key() {
    let upstream = start(vec![("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], CLIENT_KEY);
    let body = json!({"model":"gpt-5.4","input":"question","temperature":0.2,"custom_request_field":{"keep":true}});
    let request = request("/v1/responses").header("authorization", "Bearer client-key");
    let (status, _, text) = send(&gateway, request.body(Body::from(body.to_string())).unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["native_extension"]["retained"], true);
    let received = upstream.received();
    assert_eq!(received[0].headers["authorization"], "Bearer ready");
    assert_eq!(received[0].body["custom_request_field"]["keep"], true);
    assert!(received[0].body["temperature"].is_null());
    assert_eq!(received[0].body["store"], false);
    assert!(received[0].body["input"].is_array());
}

#[tokio::test]
async fn chat_and_messages_map_to_chatgpt_with_tool_history() {
    let upstream = start(vec![("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let body = json!({"model":"gpt-5.4","messages":[{"role":"user","content":"hello"}]});
    let (status, _, text) = call(&gateway, "/v1/chat/completions", body).await;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["choices"][0]["message"]["content"], "hello");
    let body = json!({"model":"gpt-5.4","max_tokens":100,"messages":[
        {"role":"user","content":"question"},
        {"role":"assistant","content":[{"type":"tool_use","id":"call1","name":"lookup","input":{"q":"x"}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"call1","content":"answer"}]}
    ],"tools":[{"name":"lookup","input_schema":{"type":"object","properties":{"q":{"type":"string"}}}}]});
    let (status, _, text) = call(&gateway, "/v1/messages", body).await;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["content"][0]["text"], "hello");
    assert!(
        upstream.received()[1].body["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "function_call_output" && item["call_id"] == "call1")
    );
}

#[tokio::test]
async fn chat_and_responses_map_to_claude_and_restore_namespaced_tools() {
    // Claude calls the tool by the name it was given.
    let tool = reply(|_, body| {
        let name = body["tools"][0]["name"].clone();
        claude_block(&body, json!({"type":"tool_use","id":"call_1","name":name,"input":{"query":"test"}}))
    });
    let upstream = start(vec![("ready", tool)]).await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready")], "");
    let body = json!({"model":"claude-sonnet-4-6","input":[
        {"type":"additional_tools","tools":[{"type":"namespace","name":"functions","tools":[{"type":"function","name":"lookup","parameters":{"type":"object","properties":{"query":{"type":"string"}}}}]}]},
        {"role":"user","content":"question"}
    ]});
    for stream in [false, true] {
        let mut body = body.clone();
        body["stream"] = stream.into();
        let (status, _, text) = call(&gateway, "/v1/responses", body).await;
        assert_eq!(status, StatusCode::OK);
        if stream {
            assert!(text.contains("\"namespace\":\"functions\""));
            assert!(text.contains("response.completed"));
        } else {
            let value: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(value["output"][0]["name"], "lookup");
            assert_eq!(value["output"][0]["namespace"], "functions");
        }
    }
    // Sent as Claude Code, the tool is named as Claude Code names MCP tools.
    let received = upstream.received();
    let name = received[0].body["tools"][0]["name"].as_str().unwrap();
    assert!(name.starts_with("mcp__") && name.ends_with("_functions__lookup"), "{name}");
    assert_eq!(received[0].headers["authorization"], "Bearer ready");
}

#[tokio::test]
async fn native_claude_preserves_extended_blocks_and_token_counts_are_exact() {
    let count = Router::new().route("/v1/messages/count_tokens", post(|| async { Json(json!({"input_tokens":42})) }));
    let upstream = start_with(vec![("ready", claude())], count).await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready")], "");
    let body = json!({"model":"claude-sonnet-4-6","max_tokens":100,"messages":[{"role":"user","content":[{"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"fake"}}]}],"custom_extension":{"keep":true}});
    let (status, _, text) = call(&gateway, "/v1/messages", body.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("native_extension"));
    let sent = &upstream.received()[0].body;
    // A client other than Claude Code gets Claude Code's date reminder ahead of its own content.
    let content = &sent["messages"][0]["content"];
    assert!(content[0]["text"].as_str().unwrap().contains("# currentDate\nToday's date is "));
    assert_eq!(content[1]["type"], "document");
    assert_eq!(sent["custom_extension"]["keep"], true);
    let (status, _, text) = call(&gateway, "/v1/messages/count_tokens", body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["input_tokens"], 42);
}

#[tokio::test]
async fn authentication_and_translation_errors_make_no_upstream_requests() {
    let upstream = start(vec![("ready", claude())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready")], CLIENT_KEY);
    let (status, _, _) = call(&gateway, "/v1/responses", json!({"model":"claude-sonnet-4-6","input":"question"})).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let authenticated = |body: Value| {
        request("/v1/responses")
            .header("authorization", "Bearer client-key")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let file = json!({"model":"claude-sonnet-4-6","input":[{"role":"user","content":[{"type":"input_file","file_id":"provider-owned"}]}]});
    let (status, _, _) = send(&gateway, authenticated(file)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for body in [
        json!({"model":"claude-sonnet-4-6(high)","input":"question","output_config":"invalid"}),
        json!({"model":"claude-sonnet-4-6","input":"question","stream":"true"}),
        json!({"model":"claude-sonnet-4-6","input":[123]}),
        json!({"model":"claude-sonnet-4-6","input":"question","tools":"invalid"}),
    ] {
        let (status, _, _) = send(&gateway, authenticated(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    assert!(upstream.received().is_empty());
}

#[tokio::test]
async fn a_third_provider_uses_the_gateway_without_a_provider_switch() {
    struct CustomProvider {
        url: String,
    }
    impl Provider for CustomProvider {
        fn id(&self) -> &'static str {
            "custom"
        }
        fn format(&self) -> Upstream {
            Upstream::Claude
        }
        fn accepts_model(&self, model: &str) -> bool {
            model == "custom-model"
        }
        fn prepare(
            &self,
            request: proxi::providers::Request<'_>,
            _credentials: &Credentials,
        ) -> proxi::Result<proxi::providers::PreparedRequest> {
            let mut body = request.body;
            body["stream"] = request.stream.into();
            Ok(proxi::providers::PreparedRequest {
                url: format!("{}/v1/messages", self.url),
                headers: HeaderMap::new(),
                body,
                restore: None,
            })
        }
        fn import_credentials(&self, _value: Value) -> proxi::Result<Credentials> {
            Ok(credentials("custom"))
        }
    }
    // The provider sends no credentials, so the upstream sees no token.
    let upstream = start(vec![("", claude())]).await;
    let mut registry = Registry::default();
    registry.register(Arc::new(CustomProvider { url: upstream.url.clone() })).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    store.insert("custom", credentials("custom"), Some("custom")).unwrap();
    let gateway = Gateway::load(registry, store, Settings::default()).unwrap();
    let (status, _, text) = call(
        &gateway,
        "/v1/chat/completions",
        json!({"model":"custom-model","messages":[{"role":"user","content":"question"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("hello"));
}

#[tokio::test]
async fn gzip_request_and_upstream_sse_are_decoded_with_the_normal_pipeline() {
    use base64::Engine;
    let compressed = Router::new().route(
        "/compressed/responses",
        post(|| async {
            let payload = base64::engine::general_purpose::STANDARD.decode("H4sIAAAAAAAC/1WNQQrCQAxF9z2FZC0eYK4iUuIklJF2MjQZUEvv3oxKqWQReHk/n9AwnBawV2EIMLMWycqXKFMZ2ZjgvEMICyT6Wf3wTsWPcn9wtEPUmRpaVWfHL1KtVBeve9nEqji0wCxjA6iaPJvNUZRsnP/874fe+NmEzwpAHIW8YL35rF23Ack0YK/RAAAA").unwrap();
            ([("content-type", "text/event-stream"), ("content-encoding", "gzip")], payload)
        }),
    );
    let upstream = start_with(vec![("ready", chatgpt())], compressed).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let payload = base64::engine::general_purpose::STANDARD
        .decode("H4sIAAAAAAAC/6tWys1PSc1RslJQSi8o0TXVM1HSUVDKzCsoLQGJJefnFhSlFhenpigUlqYWl2Tm5ynVAgCCZsFmNAAAAA==")
        .unwrap();
    let (status, _, _) =
        send(&gateway, request("/v1/responses").header("content-encoding", "gzip").body(Body::from(payload)).unwrap())
            .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(upstream.received()[0].body["input"][0]["content"][0]["text"], "compressed question");
    let mut registry = Registry::default();
    registry
        .register(Arc::new(OpenAiOAuth::with_endpoints(
            format!("{}/compressed", upstream.url),
            format!("{}/token", upstream.url),
        )))
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    store.insert("openai-oauth", credentials("ready"), Some("test")).unwrap();
    let compressed = Gateway::load(registry, store, Settings::default()).unwrap();
    let (status, _, text) = call(&compressed, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["id"], "resp_gzip");
    assert_eq!(value["output"][0]["content"][0]["text"], "decoded");
}

#[tokio::test]
async fn upstream_error_messages_reach_native_and_translated_clients() {
    let too_long = reply(|_, _| {
        status(
            400,
            json!({"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 250000 tokens > 200000 maximum"}}),
        )
    });
    let upstream = start(vec![("toolong", too_long)]).await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "toolong")], "");
    let messages =
        json!({"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"question"}]});
    let (status, _, text) = call(&gateway, "/v1/messages", messages).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(body["error"]["message"].as_str().unwrap().starts_with("prompt is too long"));
    let chat = json!({"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"question"}]});
    let (status, _, text) = call(&gateway, "/v1/chat/completions", chat).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_str(&text).unwrap();
    assert!(body["error"]["message"].as_str().unwrap().starts_with("prompt is too long"));
    // A client error is not retried and does not cool the account down.
    assert_eq!(upstream.calls().len(), 2);
}

#[tokio::test]
async fn anthropic_api_keys_send_plain_messages_requests() {
    let upstream = start(vec![("sk-ant-api-key", claude())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-api", "sk-ant-api-key")], "");
    let (status, _, text) = call(
        &gateway,
        "/v1/messages",
        json!({"model":"claude-sonnet-4-6","max_tokens":16,"system":"be brief","messages":[{"role":"user","content":"question"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let received = upstream.received();
    let (headers, body) = (&received[0].headers, &received[0].body);
    assert_eq!(headers["x-api-key"], "sk-ant-api-key");
    assert!(headers.get("authorization").is_none());
    assert!(headers.get("anthropic-beta").is_none());
    assert!(headers.get("x-app").is_none());
    // A client that marks no cache breakpoints gets Claude Code's, with the default five-minute lifetime.
    assert_eq!(body["system"], json!([{"type":"text","text":"be brief","cache_control":{"type":"ephemeral"}}]));
    assert_eq!(body["messages"][0]["content"][0]["cache_control"], json!({"type":"ephemeral"}));
    assert!(body["metadata"].is_null());
}

#[tokio::test]
async fn claude_gets_tools_whose_property_names_it_refuses_as_described_schemas() {
    let upstream = start(vec![("sk-ant-api-key", claude())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-api", "sk-ant-api-key")], "");
    let parameters = json!({"type":"object","properties":{"not[labels]":{"type":"array","items":{"type":"string"}}}});
    let (status, _, text) = call(
        &gateway,
        "/v1/chat/completions",
        json!({"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"find issues"}],
            "tools":[{"type":"function","function":{"name":"search","description":"Search issues.","parameters":parameters}}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let tool = &upstream.received()[0].body["tools"][0];
    assert_eq!(tool["input_schema"], json!({"type":"object"}));
    assert!(tool["description"].as_str().unwrap().contains(r#""not[labels]""#), "{tool}");
}

#[tokio::test]
async fn a_reasoning_model_that_refuses_sampling_settings_is_asked_again_without_them() {
    let key = reply(|_, body| {
        if body.get("temperature").is_some() {
            let error = json!({"error":{"message":"Unsupported parameter: 'temperature' is not supported with this model.",
                "type":"invalid_request_error","param":"temperature","code":"unsupported_parameter"}});
            status(400, error)
        } else {
            responses_hello(&body)
        }
    });
    let upstream = start(vec![("sk-key", key)]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-api", "sk-key")], "");
    let body = json!({"model":"gpt-5.9-preview","max_tokens":64,"temperature":0.2,"top_p":0.9,
        "messages":[{"role":"user","content":"question"}]});
    let (status, _, text) = call(&gateway, "/v1/messages", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let received = upstream.received();
    assert_eq!(received.len(), 2);
    assert!(received[1].body.get("temperature").is_none() && received[1].body.get("top_p").is_none());
}

#[tokio::test]
async fn translated_api_key_requests_keep_public_api_fields() {
    // The model cannot reason, and says so only when asked for encrypted reasoning.
    let key = reply(|_, body| {
        if !body["reasoning"].is_null() || !body["include"].is_null() {
            status(
                400,
                json!({"error":{"message":"Encrypted content is not supported with this model.","param":"include"}}),
            )
        } else {
            responses_hello(&body)
        }
    });
    let upstream = start(vec![("sk-key", key)]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-api", "sk-key")], "");
    let (status, _, text) = call(
        &gateway,
        "/v1/chat/completions",
        json!({"model":"gpt-4o-mini","temperature":0.3,"max_tokens":50,"messages":[{"role":"user","content":"question"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let received = upstream.received();
    assert_eq!(received.len(), 2);
    // The model list does not say the model cannot reason, so the first request asks for encrypted reasoning.
    assert_eq!(received[0].body["include"], json!(["reasoning.encrypted_content"]));
    let body = &received[1].body;
    assert_eq!(body["temperature"], 0.3);
    assert_eq!(body["max_output_tokens"], 50);
    assert!(body["reasoning"].is_null() && body["include"].is_null());
    // The rejection is remembered, so the next request leaves reasoning out from the start.
    let (status, _, text) = call(
        &gateway,
        "/v1/chat/completions",
        json!({"model":"gpt-4o-mini","messages":[{"role":"user","content":"again"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let received = upstream.received();
    assert_eq!(received.len(), 3);
    assert!(received[2].body["include"].is_null());
}

#[tokio::test]
async fn claude_code_on_gpt_gets_a_prompt_cache_key_per_agent() {
    let upstream = start(vec![("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let body = json!({"model":"gpt-5.4","max_tokens":16,"messages":[{"role":"user","content":"question"}]});
    for agent in [None, None, Some("agent-7")] {
        let mut request = request("/v1/messages").header("x-claude-code-session-id", "6f9d0c8e-session");
        if let Some(agent) = agent {
            request = request.header("x-claude-code-agent-id", agent);
        }
        let (status, _, _) = send(&gateway, request.body(Body::from(body.to_string())).unwrap()).await;
        assert_eq!(status, StatusCode::OK);
    }
    let received = upstream.received();
    let keys =
        received.iter().map(|sent| sent.body["prompt_cache_key"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(keys[0], keys[1]);
    assert_ne!(keys[0], keys[2]);
    assert!(uuid::Uuid::parse_str(&keys[0]).is_ok());
    // ChatGPT keys its prompt cache by session, so the session header carries the same key.
    assert_eq!(received[0].headers["session_id"], keys[0].as_str());
}

#[tokio::test]
async fn generated_images_reach_translated_clients() {
    let image = reply(|_, body| {
        let item =
            json!({"type":"image_generation_call","result":"encoded-image","output_format":"png","size":"1024x1024"});
        let mut events = responses_hello_events(&body);
        events.insert(2, json!({"type":"response.output_item.done","output_index":1,"item":item}));
        events[3]["response"]["output"] = json!([item]);
        split(sse_body(&events))
    });
    let upstream = start(vec![("ready", image)]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let body = json!({"model":"gpt-5.4","messages":[{"role":"user","content":"draw a cat"}]});
    let (status, _, text) = call(&gateway, "/v1/chat/completions", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    let message = &value["choices"][0]["message"];
    assert_eq!(message["content"], "hello");
    assert_eq!(message["images"][0]["image_url"]["url"], "data:image/png;base64,encoded-image");
}

#[tokio::test]
async fn web_pages_cannot_use_a_gateway_without_client_keys() {
    let upstream = start(vec![("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let send_with = |headers: &[(&str, &str)]| {
        let mut request = request("/v1/responses");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::from(json!({"model":"gpt-5.4","input":"question"}).to_string())).unwrap();
        let gateway = gateway.clone();
        async move { send(&gateway, request).await.0 }
    };
    // Coding clients on this machine name it by address or as localhost.
    for host in ["127.0.0.1:7769", "localhost:7769", "[::1]:7769", "localhost"] {
        assert_eq!(send_with(&[("host", host)]).await, StatusCode::OK, "{host}");
    }
    // A page anywhere, a sandboxed frame, a page on a name rebound to this machine, and a fetch from a page all show.
    for headers in [
        &[("origin", "https://example.com")][..],
        &[("origin", "null")],
        &[("origin", "http://app.localhost:3000")],
        &[("host", "rebound.example.com:7769")],
        &[("host", "app.localhost:7769")],
        &[("sec-fetch-mode", "no-cors")],
    ] {
        assert_eq!(send_with(headers).await, StatusCode::UNAUTHORIZED, "{headers:?}");
    }

    // A browser opens WebSockets without any CORS check, so the upgrade is refused too.
    let proxy = common::serve(gateway.router()).await;
    let response = proxi::gateway::http_client()
        .unwrap()
        .websocket(format!("{}/v1/responses", proxy.url.replace("http://", "ws://")))
        .header("origin", "https://example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // A web app the user gives a key to is served.
    let (gateway, _dir) = common::gateway(&upstream, &[("openai-oauth", "ready")], CLIENT_KEY);
    let request = request("/v1/responses")
        .header("origin", "https://example.com")
        .header("authorization", "Bearer client-key")
        .body(Body::from(json!({"model":"gpt-5.4","input":"question"}).to_string()))
        .unwrap();
    assert_eq!(send(&gateway, request).await.0, StatusCode::OK);
}

#[tokio::test]
async fn chat_cache_keys_are_caller_scoped_and_explicit_keys_win() {
    let upstream = start(vec![("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "[keys]\na='client-a'\nb='client-b'\n");
    let mut body = json!({"model":"gpt-5.4","messages":[{"role":"user","content":"hello"}]});
    for key in ["client-a", "client-a", "client-b", "client-b"] {
        if upstream.received().len() == 3 {
            body["prompt_cache_key"] = "explicit".into();
        }
        let req = request("/v1/chat/completions")
            .header("x-api-key", key)
            .header("x-session-id", "one")
            .body(Body::from(body.to_string()))
            .unwrap();
        let (status, _, text) = send(&gateway, req).await;
        assert_eq!(status, 200, "{text}");
    }
    let received = upstream.received();
    let keys: Vec<_> = received.iter().map(|r| r.body["prompt_cache_key"].as_str().unwrap()).collect();
    assert_eq!(keys[0], keys[1]);
    assert_ne!(keys[0], keys[2]);
    assert_eq!(keys[3], "explicit");
    body["messages"][0]["content"] =
        json!([{"type":"text","text":"describe"},{"type":"video_url","video_url":{"url":"https://example.com/video"}}]);
    let req =
        request("/v1/chat/completions").header("x-api-key", "client-a").body(Body::from(body.to_string())).unwrap();
    let (status, _, text) = send(&gateway, req).await;
    assert_eq!(status, 400, "{text}");
    assert!(text.contains("video_url"));
    assert_eq!(upstream.received().len(), 4);
}

#[tokio::test]
async fn claude_56_keeps_adaptive_thinking_with_tools() {
    let upstream = start(vec![("ready", claude())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("anthropic-oauth", "ready")], "");
    for model in ["claude-opus-5-6", "claude-sonnet-5-6"] {
        let body = json!({"model":model,"messages":[{"role":"user","content":"search"}],"max_tokens":4096,
            "thinking":{"type":"enabled","budget_tokens":1024},"tool_choice":{"type":"any"},
            "tools":[{"type":"web_search_20250305","name":"web_search"}]});
        let (status, _, text) = call(&gateway, "/v1/messages", body).await;
        assert_eq!(status, 200, "{text}");
        let received = upstream.received();
        let sent = received.last().unwrap();
        assert_eq!(sent.body["thinking"]["type"], "adaptive");
        assert!(sent.body["thinking"]["budget_tokens"].is_null());
        assert_eq!(sent.body["tool_choice"]["type"], "auto");
        assert_eq!(sent.body["tools"][0]["name"], "web_search");
        let betas = sent.headers["anthropic-beta"].to_str().unwrap();
        assert!(betas.contains("per-turn-control") && betas.contains("mid-conversation-tool-changes"), "{betas}");
    }
}
