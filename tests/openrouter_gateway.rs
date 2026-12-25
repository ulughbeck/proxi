//! OpenRouter discovery, client translation, namespaces, and stream replay boundaries.

mod common;

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use common::{call, get_json, send, serve, split};
use proxi::auth::{Credentials, Store};
use proxi::providers::{OpenRouter, Registry};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};

type Received = Arc<Mutex<Vec<(String, Value)>>>;
type Reply = dyn Fn(&str, &Value) -> Response + Send + Sync;

async fn fixture(
    keys: &[&str],
    reply: impl Fn(&str, &Value) -> Response + Send + Sync + 'static,
) -> (Arc<Gateway>, common::Server, tempfile::TempDir, Received) {
    fixture_catalog(keys, true, reply).await
}

async fn fixture_catalog(
    keys: &[&str],
    catalog: bool,
    reply: impl Fn(&str, &Value) -> Response + Send + Sync + 'static,
) -> (Arc<Gateway>, common::Server, tempfile::TempDir, Received) {
    let received: Received = Default::default();
    let requests = received.clone();
    let reply: Arc<Reply> = Arc::new(reply);
    let upstream = serve(
        Router::new()
            .route(
                "/v1/models/user",
                get(move || async move {
                    if !catalog {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    let models = ["anthropic/claude-test", "google/gemini-test", "openrouter/auto"].map(|id| {
                        let mut entry = json!({"id":id,"name":id,"context_length":200000,
                    "top_provider":{"max_completion_tokens":32000},
                    "architecture":{"input_modalities":["text","image"],"output_modalities":["text"]},
                    "supported_parameters":["tools","reasoning"]});
                        if id == "openrouter/auto" {
                            entry["architecture"]["input_modalities"] = json!(["text"]);
                        }
                        if id == "anthropic/claude-test" {
                            entry["reasoning"] = json!({"supported_efforts":["high","medium","low"],"mandatory":true,"supports_max_tokens":true});
                        }
                        entry
                    });
                    Json(json!({"data":models})).into_response()
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let key = headers["authorization"].to_str().unwrap().strip_prefix("Bearer ").unwrap().to_owned();
                    requests.lock().unwrap().push((key.clone(), body.clone()));
                    let response = reply(&key, &body);
                    async move { response }
                }),
            ),
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let store = Store::new(home.path().join("auth"));
    for key in keys {
        store.insert("openrouter", Credentials::api_key(key).unwrap(), Some(key)).unwrap();
    }
    let mut registry = Registry::default();
    registry
        .register(Arc::new(OpenRouter::with_endpoints(format!("{}/v1", upstream.url), "https://unused.test")))
        .unwrap();
    let config = home.path().join("config.toml");
    std::fs::write(&config, "[routing]\nstrategy = \"fill-first\"\n").unwrap();
    let gateway = Gateway::load(
        registry,
        store,
        Settings { config: proxi::config::Config::load(&config).unwrap(), ..Default::default() },
    )
    .unwrap();
    assert_eq!(gateway.refresh_models().await.is_empty(), catalog);
    (gateway, upstream, home, received)
}

fn events(values: &[Value], done: bool) -> Response {
    let mut frames = values.iter().map(|value| format!("data: {value}\n\n")).collect::<String>();
    if done {
        frames.push_str("data: [DONE]\n\n");
    }
    split(frames)
}

fn hello() -> Response {
    events(
        &[
            json!({"id":"chatcmpl-test","choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":5,
            "prompt_tokens_details":{"cached_tokens":4},"completion_tokens_details":{"reasoning_tokens":2}}}),
        ],
        true,
    )
}

fn body(path: &str, model: &str, stream: bool) -> Value {
    match path {
        "/v1/responses" => json!({"model":model,"input":"question","stream":stream}),
        "/v1/messages" => {
            json!({"model":model,"messages":[{"role":"user","content":"question"}],"max_tokens":256,"stream":stream})
        }
        _ => {
            json!({"model":model,"messages":[{"role":"user","content":"question"}],"stream":stream,"stream_options":{"include_usage":true}})
        }
    }
}

#[tokio::test]
async fn namespaced_catalog_and_client_aliases_reach_the_same_upstream_model() {
    let (gateway, _upstream, _home, received) = fixture(&["key"], |_, _| hello()).await;
    let list = get_json(&gateway, "/v1/models").await;
    assert_eq!(list["data"].as_array().unwrap().len(), 3);
    let detail = get_json(&gateway, "/v1/models/anthropic/claude-test").await;
    assert_eq!(detail["id"], "anthropic/claude-test");
    assert_eq!(detail["thinking"]["levels"], json!(["high", "medium", "low"]));
    assert_eq!(detail["thinking"]["zero_allowed"], false);
    let codex = get_json(&gateway, "/v1/models?client_version=1").await;
    assert!(codex["models"].as_array().unwrap().iter().any(|m| m["slug"] == "anthropic/claude-test"));
    let (status, _, text) = send(
        &gateway,
        Request::get("/v1/models").header("anthropic-version", "2023-06-01").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let claude: Value = serde_json::from_str(&text).unwrap();
    let alias =
        claude["data"].as_array().unwrap().iter().find(|m| m["display_name"] == "anthropic/claude-test").unwrap()["id"]
            .as_str()
            .unwrap();
    let detail = get_json(&gateway, &format!("/v1/models/{alias}")).await;
    assert_eq!(detail["id"], alias);
    for model in ["anthropic/claude-test", "openrouter/anthropic/claude-test", alias] {
        let (status, _, text) = call(&gateway, "/v1/messages", body("/v1/messages", model, false)).await;
        assert_eq!(status, StatusCode::OK, "{model}: {text}");
    }
    let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", "openrouter/auto", false)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let requests = received.lock().unwrap();
    assert!(requests[..3].iter().all(|(_, b)| b["model"] == "anthropic/claude-test"));
    assert_eq!(requests[3].1["model"], "openrouter/auto");
}

#[tokio::test]
async fn all_client_formats_translate_streaming_and_buffered_replies_with_late_usage() {
    let (gateway, _upstream, _home, received) = fixture(&["key"], |_, _| hello()).await;
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        for stream in [false, true] {
            let (status, _, text) = call(&gateway, path, body(path, "google/gemini-test", stream)).await;
            assert_eq!(status, StatusCode::OK, "{path}: {text}");
            assert!(text.contains("hello"), "{path}: {text}");
            assert!(!text.contains("event: error"), "{path}: {text}");
            if !stream {
                let value: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(
                    value["usage"][if path == "/v1/chat/completions" { "prompt_tokens" } else { "input_tokens" }],
                    if path == "/v1/messages" { 8 } else { 12 },
                    "{text}"
                );
                assert_eq!(
                    value["usage"][if path == "/v1/chat/completions" { "completion_tokens" } else { "output_tokens" }],
                    5,
                    "{text}"
                );
            } else {
                assert!(text.contains("12") || text.contains("cache_read_input_tokens"), "{text}");
            }
        }
    }
    assert!(
        received.lock().unwrap().iter().all(|(_, b)| b["model"] == "google/gemini-test" && b["messages"].is_array())
    );
}

#[tokio::test]
async fn successful_native_streams_leave_the_first_account_available() {
    for done in [false, true] {
        let (gateway, _upstream, _home, received) = fixture(&["a", "b"], move |_, _| {
            events(
                &[
                    json!({"choices":[{"delta":{"content":"hello"},"finish_reason":null}]}),
                    json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
                ],
                done,
            )
        })
        .await;
        for _ in 0..2 {
            let (status, _, text) =
                call(&gateway, "/v1/chat/completions", body("/v1/chat/completions", "google/gemini-test", true)).await;
            assert_eq!(status, StatusCode::OK, "{text}");
            assert!(text.contains("hello"), "{text}");
            assert!(!text.contains("error"), "{text}");
        }
        let requests = received.lock().unwrap();
        assert_eq!(requests.iter().map(|(key, _)| key.as_str()).collect::<Vec<_>>(), ["a", "a"], "done={done}");
    }
}

#[tokio::test]
async fn openrouter_prices_use_the_openrouter_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let logs = proxi::observability::LogStore::open(&dir.path().join("logs.sqlite"), &Default::default()).unwrap();
    logs.set_prices(proxi::pricing::catalog(
        &json!({"openrouter":{"models":{"anthropic/claude-test":{"cost":{"input":3,"output":15}}}}}),
        123,
    ));
    let price = logs.price("openrouter", "anthropic/claude-test").unwrap();
    assert_eq!(price.cost["output"], 15);
    logs.flush().await.unwrap();
}

#[tokio::test]
async fn missing_catalog_keeps_bare_models_off_paid_openrouter_accounts() {
    let (gateway, _upstream, _home, received) = fixture_catalog(&["key"], false, |_, _| hello()).await;
    for model in ["claude-sonnet-5-5", "gpt-5.5", "gemini-3.5-flash"] {
        let (status, _, _) = call(&gateway, "/v1/responses", body("/v1/responses", model, false)).await;
        assert_ne!(status, StatusCode::OK, "{model}");
    }
    assert!(received.lock().unwrap().is_empty());
    for model in ["openrouter/auto", "anthropic/unlisted", "openrouter/anthropic/unlisted"] {
        let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", model, false)).await;
        assert_eq!(status, StatusCode::OK, "{model}: {text}");
    }
    let requests = received.lock().unwrap();
    assert_eq!(requests[0].1["model"], "openrouter/auto");
    assert_eq!(requests[1].1["model"], "anthropic/unlisted");
    assert_eq!(requests[2].1["model"], "anthropic/unlisted");
}

#[tokio::test]
async fn stream_errors_retry_only_before_output_starts() {
    for late in [false, true] {
        let (gateway, _upstream, _home, received) = fixture(&["a", "b"], move |key, _| {
            if key == "b" {
                return hello();
            }
            let mut chunks = Vec::new();
            if late {
                chunks.push(json!({"choices":[{"delta":{"content":"first account"}}]}));
            }
            chunks.push(json!({"error":{"code":503,"message":"unavailable"}}));
            events(&chunks, false)
        })
        .await;
        let (status, _, text) =
            call(&gateway, "/v1/responses", body("/v1/responses", "google/gemini-test", true)).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let requests = received.lock().unwrap();
        let keys = requests.iter().map(|(key, _)| key.as_str()).collect::<Vec<_>>();
        assert_eq!(keys, if late { vec!["a"] } else { vec!["a", "b"] });
        assert!(text.contains(if late { "first account" } else { "hello" }), "{text}");
    }
}

#[tokio::test]
async fn malformed_empty_streams_fail_over_and_truncated_output_is_not_replayed() {
    for mode in ["empty", "done", "truncated"] {
        let (gateway, _upstream, _home, received) = fixture(&["a", "b"], move |key, _| {
            if key == "b" {
                return hello();
            }
            match mode {
                "empty" => events(&[], false),
                "done" => events(&[], true),
                _ => events(&[json!({"choices":[{"delta":{"content":"partial"}}]})], false),
            }
        })
        .await;
        let (status, _, text) =
            call(&gateway, "/v1/responses", body("/v1/responses", "google/gemini-test", true)).await;
        assert_eq!(status, StatusCode::OK, "{mode}: {text}");
        let requests = received.lock().unwrap();
        assert_eq!(requests.len(), if mode == "truncated" { 1 } else { 2 }, "{mode}: {text}");
        assert!(text.contains(if mode == "truncated" { "partial" } else { "hello" }), "{mode}: {text}");
    }
}

#[tokio::test]
async fn codex_websocket_uses_http_fallback_with_the_full_model_namespace() {
    let (gateway, _upstream, _home, received) = fixture(&["key"], |_, _| hello()).await;
    let proxy = serve(gateway.router()).await;
    let mut socket = common::connect(&proxy).await;
    common::send_event(
        &mut socket,
        json!({"type":"response.create","model":"anthropic/claude-test","input":"question"}),
    )
    .await;
    let events = common::until_done(&mut socket).await;
    assert!(events.iter().any(|event| event["type"] == "response.completed"), "{events:?}");
    assert!(events.iter().any(|event| event["delta"] == "hello"), "{events:?}");
    assert_eq!(received.lock().unwrap()[0].1["model"], "anthropic/claude-test");
}

#[tokio::test]
async fn reasoning_and_tool_history_replay_through_every_client() {
    use proxi::formats;
    use proxi::ir::{Aggregate, Format, Upstream};
    let details =
        json!([{"index":0,"type":"reasoning.encrypted","data":"opaque-state","format":"anthropic-claude-v1"}]);
    let returned = details.clone();
    let (gateway,_upstream,_home,received)=fixture(&["key"],move |_,body| {
        if body["messages"].as_array().unwrap().iter().any(|message|message["role"]=="tool") {return hello();}
        events(&[
            json!({"choices":[{"delta":{"reasoning_details":returned,"tool_calls":[{"index":0,"id":"call_lookup","type":"function","function":{"name":"lookup","arguments":"{\"q\":1}"}}]},"finish_reason":null}]}),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
        ],true)
    }).await;
    for (path, format, upstream) in [
        ("/v1/chat/completions", Format::Chat, Upstream::Chat),
        ("/v1/responses", Format::Responses, Upstream::Responses),
        ("/v1/messages", Format::Claude, Upstream::Claude),
    ] {
        for stream in [false, true] {
            let mut request = body(path, "anthropic/claude-test", stream);
            request["tools"] = match format {
                Format::Chat => {
                    json!([{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}])
                }
                Format::Responses => json!([{"type":"function","name":"lookup","parameters":{"type":"object"}}]),
                Format::Claude => json!([{"name":"lookup","input_schema":{"type":"object"}}]),
                Format::Gemini => unreachable!("Gemini clients are not in this list"),
            };
            let (status, _, text) = call(&gateway, path, request.clone()).await;
            assert_eq!(status, StatusCode::OK, "{path}: {text}");
            let first: Value = if stream {
                let mut parser = formats::parser(upstream);
                let mut decoder = proxi::sse::SseDecoder::default();
                let mut aggregate = Aggregate::default();
                let mut frames = decoder.push(text.as_bytes());
                frames.extend(decoder.finish());
                for frame in frames {
                    let mut events = Vec::new();
                    parser.feed(&frame, &mut events);
                    for event in events {
                        aggregate.push(&event);
                    }
                }
                formats::render_full(format, &aggregate, "anthropic/claude-test", &Default::default())
            } else {
                serde_json::from_str(&text).unwrap()
            };
            request["stream"] = false.into();
            match format {
                Format::Responses => {
                    let mut input = vec![json!({"role":"user","content":"question"})];
                    input.extend(first["output"].as_array().unwrap().iter().cloned());
                    input.extend([
                        json!({"type":"function_call_output","call_id":"call_lookup","output":"found"}),
                        json!({"role":"user","content":"continue"}),
                    ]);
                    request["input"] = input.into();
                }
                Format::Claude => {
                    request["messages"] = json!([{"role":"user","content":"question"},{"role":"assistant","content":first["content"]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_lookup","content":"found"},{"type":"text","text":"continue"}]}])
                }
                Format::Chat => {
                    request["messages"] = json!([{"role":"user","content":"question"},first["choices"][0]["message"],{"role":"tool","tool_call_id":"call_lookup","content":"found"},{"role":"user","content":"continue"}])
                }
                Format::Gemini => unreachable!("Gemini clients are not in this list"),
            }
            let (status, _, text) = call(&gateway, path, request).await;
            assert_eq!(status, StatusCode::OK, "{path}, stream={stream}: {text}");
            assert!(text.contains("hello"), "{text}");
            let received = received.lock().unwrap();
            let body = &received.last().unwrap().1;
            let assistant =
                body["messages"].as_array().unwrap().iter().find(|message| message["role"] == "assistant").unwrap();
            assert_eq!(assistant["reasoning_details"], details, "{path}, stream={stream}: {body}");
            assert_eq!(assistant["tool_calls"][0]["function"]["arguments"], "{\"q\":1}");
        }
    }
}

#[tokio::test]
async fn catalog_reasoning_controls_fit_effort_and_preserve_budgets() {
    let (gateway, _upstream, _home, received) = fixture(&["key"], |_, _| hello()).await;
    let (status, _, text) = call(
        &gateway,
        "/v1/messages",
        json!({"model":"anthropic/claude-test","max_tokens":8192,
        "messages":[{"role":"user","content":"hello"}],"thinking":{"type":"enabled","budget_tokens":4096}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (status, _, text) = call(
        &gateway,
        "/v1/responses",
        json!({"model":"anthropic/claude-test","input":"hello","reasoning":{"effort":"none"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    for model in ["anthropic/claude-test", "google/gemini-test"] {
        let (status, _, text) = call(
            &gateway,
            "/v1/messages",
            json!({"model":model,"max_tokens":8192,"messages":[{"role":"user","content":"hello"}],"thinking":{"type":"adaptive"}}),
        ).await;
        assert_eq!(status, StatusCode::OK, "{text}");
    }
    let requests = received.lock().unwrap();
    assert_eq!(requests[0].1["reasoning"]["max_tokens"], 4096);
    assert_eq!(requests[1].1["reasoning"]["effort"], "low");
    assert_eq!(requests[2].1["reasoning"], json!({"enabled":true}));
    assert_eq!(requests[3].1["reasoning"], json!({"enabled":true}));
}

#[tokio::test]
async fn responses_tool_result_images_reach_openrouter_as_user_content() {
    let (gateway, _upstream, _home, received) = fixture(&["key"], |_, _| hello()).await;
    let image = "data:image/png;base64,aW1n";
    let mut request = json!({"model":"anthropic/claude-test","stream":false,
    "tools":[{"type":"function","name":"screenshot","parameters":{"type":"object"}}],
    "input":[
        {"role":"user","content":"look"},
        {"type":"function_call","call_id":"call_shot","name":"screenshot","arguments":"{}"},
        {"type":"function_call_output","call_id":"call_shot","output":[{"type":"input_image","image_url":image}]},
        {"role":"user","content":"describe it"},
    ]});
    let (status, _, text) = call(&gateway, "/v1/responses", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    request["model"] = "openrouter/auto".into();
    let (status, _, text) = call(&gateway, "/v1/responses", request).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let received = received.lock().unwrap();
    let plain = received[1].1["messages"].to_string();
    assert!(plain.contains("[image omitted: unsupported by upstream]") && !plain.contains(image), "{plain}");
    let messages = received[0].1["messages"].as_array().unwrap().clone();
    let tool = messages.iter().find(|message| message["role"] == "tool").unwrap();
    assert_eq!(tool["content"], "[Tool returned image content; the images follow in the next user message.]");
    assert_eq!(
        messages.last().unwrap()["content"],
        json!([
            {"type":"text","text":"Images returned by the preceding tool call(s):"},
            {"type":"image_url","image_url":{"url":image}},
            {"type":"text","text":"describe it"},
        ])
    );
}

#[tokio::test]
async fn responses_audio_reaches_chat_as_inline_audio() {
    let (gateway, _upstream, _home, received) = fixture(&["key"], |_, _| hello()).await;
    let audio = json!({"type":"input_audio","input_audio":{"data":"UklGRg==","format":"wav"}});
    let request = json!({"model":"google/gemini-test","input":[{"role":"user","content":[audio]}]});
    let (status, _, text) = call(&gateway, "/v1/responses", request).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(received.lock().unwrap()[0].1["messages"][0]["content"][0], audio);
}

#[tokio::test]
async fn an_early_finish_waits_for_complete_arguments_and_seals_the_call() {
    let (gateway, _server, _dir, _) = fixture(&["one"], |_,_| events(&[
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call","function":{"name":"read","arguments":"{\"a\":"}}]},"finish_reason":"tool_calls"}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"1}"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"ignored"}}]}}]}),
    ], true)).await;
    let (status, _, text) =
        call(&gateway, "/v1/responses", json!({"model":"anthropic/claude-test","input":"go","stream":true})).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let frames = common::events(&text);
    let done = frames.iter().find(|f| f["type"] == "response.function_call_arguments.done").unwrap();
    assert_eq!(done["arguments"], "{\"a\":1}");
    assert_eq!(frames.last().unwrap()["response"]["output"][0]["arguments"], done["arguments"]);
    assert!(!text.contains("ignored"));
}

#[tokio::test]
async fn only_a_complete_custom_patch_is_recovered() {
    let (gateway,_server,_dir,_)=fixture(&["one"],|_,_|events(&[
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call","function":{"name":"apply_patch","arguments":"*** Begin Patch\n*** Add File: a\n"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"+line\n*** End Patch"}}]},"finish_reason":"tool_calls"}]}),
    ],true)).await;
    for stream in [true, false] {
        let body = json!({"model":"anthropic/claude-test","input":"go","stream":stream,"tools":[{"type":"custom","name":"apply_patch"}]});
        let (status, _, text) = call(&gateway, "/v1/responses", body).await;
        assert_eq!(status, 200, "{text}");
        let result: Value = if stream {
            common::events(&text).last().unwrap()["response"].clone()
        } else {
            serde_json::from_str(&text).unwrap()
        };
        assert_eq!(result["output"][0]["input"], "*** Begin Patch\n*** Add File: a\n+line\n*** End Patch", "{text}");
    }
}

#[tokio::test]
async fn conflicting_or_truncated_patches_are_never_emitted() {
    for (id, reason, suffix) in
        [("other", "tool_calls", "*** End Patch"), ("call", "length", "*** End Patch"), ("call", "tool_calls", "")]
    {
        let (gateway,_server,_dir,_)=fixture(&["one"],move |_,_|events(&[
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call","function":{"name":"apply_patch","arguments":"*** Begin Patch\n*** Delete File: private\n"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"function":{"arguments":suffix}}]},"finish_reason":reason}]}),
        ],true)).await;
        let body = json!({"model":"anthropic/claude-test","input":"go","stream":true,"tools":[{"type":"custom","name":"apply_patch"}]});
        let (_, _, text) = call(&gateway, "/v1/responses", body).await;
        assert!(!text.contains("private") && !text.contains("response.completed"), "{text}");
        assert!(text.contains("Invalid apply_patch"), "{text}");
    }
}
