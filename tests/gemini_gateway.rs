//! Gemini upstream behavior through the existing client endpoints.

mod common;

use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use common::{call, serve, split};
use proxi::auth::{Credentials, Store};
use proxi::providers::{GeminiApi, GeminiOAuth, Registry};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};

type Reply = dyn Fn(&str, &str, &Value) -> Response + Send + Sync;

#[derive(Clone)]
struct Script {
    received: Arc<Mutex<Vec<(String, String, Value)>>>,
    reply: Arc<Reply>,
}

async fn dispatch(
    State(script): State<Script>,
    Path(action): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    assert!(!headers.contains_key("authorization"));
    let key = headers["x-goog-api-key"].to_str().unwrap();
    script.received.lock().unwrap().push((key.into(), action.clone(), body.clone()));
    (script.reply)(key, &action, &body)
}

async fn fixture(
    keys: &[&str],
    reply: impl Fn(&str, &str, &Value) -> Response + Send + Sync + 'static,
) -> (Arc<Gateway>, common::Server, tempfile::TempDir, Script) {
    let script = Script { received: Default::default(), reply: Arc::new(reply) };
    let upstream = serve(
        Router::new()
            .route("/v1beta/models/{action}", post(dispatch))
            .route("/v1beta/models", get(|| async {
                Json(json!({"models":[{"name":"models/gemini-test","supportedGenerationMethods":["generateContent"]}]}))
            }))
            .with_state(script.clone()),
    ).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    for key in keys {
        store.insert("gemini-api", Credentials::api_key(key).unwrap(), Some(key)).unwrap();
    }
    let mut registry = Registry::default();
    registry.register(Arc::new(GeminiApi::with_endpoint(format!("{}/v1beta", upstream.url)))).unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[routing]\nstrategy = \"fill-first\"\n").unwrap();
    let config = proxi::config::Config::load(&path).unwrap();
    let gateway = Gateway::load(registry, store, Settings { config, ..Default::default() }).unwrap();
    (gateway, upstream, dir, script)
}

fn usage() -> Value {
    json!({"promptTokenCount":10,"candidatesTokenCount":3,"thoughtsTokenCount":2,"cachedContentTokenCount":4})
}

fn answer() -> Value {
    json!({"candidates":[{"content":{"role":"model","parts":[{"text":"hello"}]},"finishReason":"STOP"}],
        "usageMetadata":usage()})
}

fn events(values: &[Value]) -> Response {
    split(values.iter().map(|value| format!("data: {value}\n\n")).collect())
}

fn body(path: &str, stream: bool) -> Value {
    match path {
        "/v1/responses" => json!({"model":"gemini-test","input":"question","stream":stream}),
        "/v1/messages" => {
            json!({"model":"gemini-test","messages":[{"role":"user","content":"question"}],"max_tokens":128,"stream":stream})
        }
        _ => {
            json!({"model":"gemini-test","messages":[{"role":"user","content":"question"}],"stream":stream,"stream_options":{"include_usage":true}})
        }
    }
}

#[tokio::test]
async fn all_client_formats_generate_with_gemini_and_keep_usage() {
    let (gateway, _server, _dir, script) = fixture(&["key"], |_, _, _| events(&[answer()])).await;
    assert!(gateway.refresh_models().await.is_empty());
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        for stream in [false, true] {
            let (status, _, text) = call(&gateway, path, body(path, stream)).await;
            assert_eq!(status, StatusCode::OK, "{path}: {text}");
            assert!(text.contains("hello"), "{path}: {text}");
            if !stream {
                let value: Value = serde_json::from_str(&text).unwrap();
                assert!(value["error"].is_null(), "{path}: {text}");
                if path == "/v1/chat/completions" {
                    assert_eq!(value["usage"]["prompt_tokens"], 10);
                    assert_eq!(value["usage"]["completion_tokens"], 5);
                } else if path == "/v1/responses" {
                    assert_eq!(value["usage"]["input_tokens"], 10);
                    assert_eq!(value["usage"]["output_tokens"], 5);
                } else {
                    assert_eq!(value["usage"]["input_tokens"], 6);
                    assert_eq!(value["usage"]["cache_read_input_tokens"], 4);
                }
            } else {
                assert!(!text.contains("event: error"), "{path}: {text}");
            }
        }
    }
    for (_, action, body) in &*script.received.lock().unwrap() {
        assert_eq!(action, "gemini-test:streamGenerateContent");
        assert_eq!(body["contents"][0]["parts"][0]["text"], "question");
        assert!(body.get("messages").is_none());
    }
}

#[tokio::test]
async fn an_unsolicited_full_json_response_is_translated_too() {
    let (gateway, _server, _dir, _) = fixture(&["key"], |_, _, _| Json(answer()).into_response()).await;
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        let (status, _, text) = call(&gateway, path, body(path, false)).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(text.contains("hello"), "{text}");
    }
}

#[tokio::test]
async fn gemini_grounding_sources_reach_responses_and_messages_clients() {
    let (gateway, _server, _dir, _) = fixture(&["key"], |_, _, _| {
        let mut value = answer();
        value["candidates"][0]["groundingMetadata"] = json!({"webSearchQueries":["rust release"],
            "groundingChunks":[{"web":{"uri":"https://rust-lang.org/learn","title":"Learn Rust"}}]});
        events(&[value])
    })
    .await;
    for path in ["/v1/responses", "/v1/messages"] {
        for stream in [false, true] {
            let (status, _, text) = call(&gateway, path, body(path, stream)).await;
            assert_eq!(status, StatusCode::OK, "{text}");
            assert!(text.contains("https://rust-lang.org/learn") && text.contains("rust release"), "{text}");
            if path == "/v1/messages" {
                assert!(text.contains("Learn Rust"), "{text}");
            }
        }
    }
}

#[tokio::test]
async fn finish_reason_without_usage_completes_only_at_clean_eof() {
    let final_chunk = json!({"candidates":[{"content":{"parts":[{"text":"hello"}]},"finishReason":"STOP"}]});
    let (gateway, _server, _dir, _) =
        fixture(&["key"], move |_, _, _| events(std::slice::from_ref(&final_chunk))).await;
    for stream in [false, true] {
        let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", stream)).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(text.contains("hello"), "{text}");
        assert!(!text.contains("event: error"), "{text}");
        assert!(text.contains(if stream { "response.completed" } else { "\"completed\"" }), "{text}");
    }
}

#[tokio::test]
async fn a_complete_antigravity_tool_response_needs_no_finish_reason() {
    // Reference: CLIProxyAPI antigravityNoFinishReasonSSE, commit 9717e325.
    let captured = json!({"response":{"candidates":[{"content":{"role":"model","parts":[
        {"thoughtSignature":"CqcECqQEARFNMg8iZ3xVniKaulgBlzhJJDlc",
         "functionCall":{"name":"bash","args":{"command":"ls -la .."},"id":"call_524881"}}
    ]}}],"modelVersion":"gemini-3.7-flash","responseId":"resp-nofr",
        "usageMetadata":{"promptTokenCount":153609,"candidatesTokenCount":17,"totalTokenCount":153720,"thoughtsTokenCount":94}}});
    let (gateway, _server, _dir, _) = fixture(&["key"], move |_, _, _| events(std::slice::from_ref(&captured))).await;
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        for stream in [false, true] {
            let (status, _, text) = call(&gateway, path, body(path, stream)).await;
            assert_eq!(status, StatusCode::OK, "{path}: {text}");
            assert!(text.contains("bash"), "{path}: {text}");
            assert!(!text.contains("unterminated") && !text.contains("event: error"), "{path}: {text}");
            if !stream {
                let value: Value = serde_json::from_str(&text).unwrap();
                assert!(value["error"].is_null(), "{path}: {text}");
                if path == "/v1/messages" {
                    assert_eq!(value["stop_reason"], "tool_use");
                }
                if path == "/v1/chat/completions" {
                    assert_eq!(value["choices"][0]["finish_reason"], "tool_calls");
                }
            }
        }
    }
}

#[tokio::test]
async fn usage_after_finish_reason_is_not_lost() {
    let (gateway, _server, _dir, _) = fixture(&["key"], |_, _, _| {
        events(&[
            json!({"candidates":[{"content":{"parts":[{"text":"hello"}]},"finishReason":"STOP"}]}),
            json!({"usageMetadata":usage()}),
        ])
    })
    .await;
    for stream in [false, true] {
        let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", stream)).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(text.contains("\"input_tokens\":10"), "{text}");
        assert!(text.contains("\"output_tokens\":5"), "{text}");
    }
}

#[tokio::test]
async fn a_gemini_refusal_can_fail_over_only_before_output() {
    for late in [false, true] {
        let (gateway, _server, _dir, script) = fixture(&["a", "b"], move |key, _, _| {
            if key == "b" {
                return events(&[answer()]);
            }
            let mut chunks = Vec::new();
            if late {
                chunks.push(json!({"candidates":[{"content":{"parts":[{"text":"first account"}]}}]}));
            }
            chunks.push(json!({"error":{"code":503,"status":"UNAVAILABLE","message":"try later"}}));
            events(&chunks)
        })
        .await;
        let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", true)).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let received = script.received.lock().unwrap();
        let keys = received.iter().map(|(key, _, _)| key.as_str()).collect::<Vec<_>>();
        if late {
            assert_eq!(keys, ["a"]);
            assert!(text.contains("first account") && text.contains("try later"), "{text}");
        } else {
            assert_eq!(keys, ["a", "b"]);
            assert!(text.contains("hello") && !text.contains("try later"), "{text}");
        }
    }
}

#[tokio::test]
async fn ordinary_finish_reasons_do_not_retry_and_an_invalid_key_does() {
    let (gateway, _server, _dir, script) = fixture(&["a", "b"], |_, _, _| {
        events(&[json!({"candidates":[{"finishReason":"OTHER"}],"usageMetadata":usage()})])
    })
    .await;
    let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", false)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(script.received.lock().unwrap().len(), 1);
    let (gateway, _server, _dir, script) = fixture(&["a", "b"], |key, _, _| {
        if key == "a" {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":{"status":"INVALID_ARGUMENT",
            "message":"API key not valid", "details":[{"reason":"API_KEY_INVALID"}]}})),
            )
                .into_response();
        }
        events(&[answer()])
    })
    .await;
    for _ in 0..2 {
        let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", false)).await;
        assert_eq!(status, StatusCode::OK, "{text}");
    }
    assert_eq!(
        script.received.lock().unwrap().iter().map(|(key, _, _)| key.as_str()).collect::<Vec<_>>(),
        ["a", "b", "b"]
    );
}

#[tokio::test]
async fn token_count_endpoints_use_gemini_counts_and_preserve_the_prompt() {
    let (gateway, _server, _dir, script) = fixture(&["key"], |_, action, _| {
        assert_eq!(action, "gemini-test:countTokens");
        Json(json!({"totalTokens":42})).into_response()
    })
    .await;
    for (path, input) in [
        (
            "/v1/responses/input_tokens",
            json!({"model":"gemini-test","instructions":"count this too","input":"question"}),
        ),
        (
            "/v1/messages/count_tokens",
            json!({"model":"gemini-test","system":"count this too","messages":[{"role":"user","content":"question"}]}),
        ),
    ] {
        let (status, _, text) = call(&gateway, path, input).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["input_tokens"], 42);
    }
    for (_, _, body) in &*script.received.lock().unwrap() {
        assert!(body.to_string().contains("count this too"), "{body}");
        assert!(body.to_string().contains("question"), "{body}");
    }
}

#[tokio::test]
async fn tool_signatures_survive_a_round_trip_through_responses_and_messages() {
    for path in ["/v1/responses", "/v1/messages"] {
        let (gateway, _server, _dir, script) = fixture(&["key"], |_, _, _| events(&[
            json!({"candidates":[{"content":{"role":"model","parts":[
                {"functionCall":{"id":"call_1","name":"lookup","args":{"q":"test"}},"thoughtSignature":"gemini-private-signature"}
            ]},"finishReason":"STOP"}],"usageMetadata":usage()}),
        ])).await;
        let mut input = body(path, false);
        input["tools"] = if path == "/v1/responses" {
            json!([{"type":"function","name":"lookup","parameters":{"type":"object","properties":{"q":{"type":"string"}}}}])
        } else {
            json!([{"name":"lookup","input_schema":{"type":"object","properties":{"q":{"type":"string"}}}}])
        };
        let (status, _, text) = call(&gateway, path, input.clone()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let output: Value = serde_json::from_str(&text).unwrap();
        if path == "/v1/responses" {
            let mut history = output["output"].as_array().unwrap().clone();
            history.push(json!({"type":"function_call_output","call_id":"call_1","output":"done"}));
            input["input"] = history.into();
        } else {
            input["messages"] = json!([
                {"role":"user","content":"question"},
                {"role":"assistant","content":output["content"]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"done"}]}
            ]);
        }
        let (status, _, text) = call(&gateway, path, input).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let received = script.received.lock().unwrap();
        let parts = received[1].2["contents"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|content| content["parts"].as_array().unwrap())
            .collect::<Vec<_>>();
        let function = parts.iter().find(|part| part["functionCall"].is_object()).unwrap();
        assert_eq!(function["thoughtSignature"], "gemini-private-signature", "{path}: {parts:?}");
        assert!(parts.iter().any(|part| part["functionResponse"]["name"] == "lookup"));
    }
}

#[tokio::test]
async fn gemini_prices_use_the_google_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let logs = proxi::observability::LogStore::open(&dir.path().join("logs.sqlite"), &Default::default()).unwrap();
    logs.set_prices(proxi::pricing::catalog(
        &json!({"google":{"models":{"gemini-test":{
            "cost":{"input":1,"output":2,"cache_read":0.1}
        }}}}),
        123,
    ));
    for provider in ["gemini-api", "gemini-oauth"] {
        let price = logs.price(provider, "gemini-test").unwrap();
        assert_eq!(price.provider, "google");
        assert_eq!(price.cost["input"], 1);
    }
    logs.flush().await.unwrap();
}

#[tokio::test]
async fn an_antigravity_account_without_a_project_gives_way_to_another() {
    // The token refresh works and the project lookup has no route, so the first account is left without a project.
    let upstream = serve(
        Router::new()
            .route("/token", post(|| async { Json(json!({"access_token":"renewed-token","expires_in":3600})) }))
            .route(
                "/v1internal:streamGenerateContent",
                post(|headers: HeaderMap, Json(input): Json<Value>| async move {
                    assert_eq!(headers["authorization"], "Bearer google-token");
                    assert_eq!(input["project"], "managed-project");
                    events(&[json!({"response":answer()})])
                }),
            ),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    let unready = Credentials {
        refresh_token: Some(proxi::auth::Secret::new("refresh")),
        email: Some("first@example.invalid".into()),
        ..Credentials::default()
    };
    store.insert("gemini-oauth", unready, Some("a-unready")).unwrap();
    let ready = Credentials {
        access_token: proxi::auth::Secret::new("google-token"),
        project_id: Some("managed-project".into()),
        email: Some("second@example.invalid".into()),
        ..Credentials::default()
    };
    store.insert("gemini-oauth", ready, Some("b-ready")).unwrap();
    let mut registry = Registry::default();
    registry
        .register(Arc::new(GeminiOAuth::with_endpoints(
            &upstream.url,
            format!("{}/token", upstream.url),
            format!("{}/unused-userinfo", upstream.url),
        )))
        .unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[routing]\nstrategy = \"fill-first\"\n").unwrap();
    let config = proxi::config::Config::load(&path).unwrap();
    let gateway = Gateway::load(registry, store.clone(), Settings { config, ..Settings::default() }).unwrap();
    for _ in 0..2 {
        let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", false)).await;
        assert_eq!(status, StatusCode::OK, "{text}");
    }
    // The first account was tried: its refreshed token is saved.
    assert_eq!(store.read("a-unready").unwrap().credentials.access_token.expose(), "renewed-token");
}

#[tokio::test]
async fn antigravity_oauth_streams_are_unwrapped_for_every_client() {
    let upstream = serve(Router::new().route(
        "/v1internal:streamGenerateContent",
        post(|headers: HeaderMap, Json(input): Json<Value>| async move {
            assert_eq!(headers["authorization"], "Bearer google-token");
            assert!(!headers.contains_key("x-goog-api-key"));
            assert_eq!(input["project"], "managed-project");
            assert_eq!(input["model"], "gemini-test");
            assert_eq!(input["request"]["contents"][0]["parts"][0]["text"], "question");
            assert!(input.get("allowedCreditTypes").is_none());
            events(&[json!({"response":answer()})])
        }),
    ))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    let credentials = Credentials {
        access_token: proxi::auth::Secret::new("google-token"),
        project_id: Some("managed-project".into()),
        email: Some("fake@example.invalid".into()),
        ..Credentials::default()
    };
    store.insert("gemini-oauth", credentials, Some("gemini-account")).unwrap();
    let mut registry = Registry::default();
    registry
        .register(Arc::new(GeminiOAuth::with_endpoints(
            &upstream.url,
            format!("{}/unused-token", upstream.url),
            format!("{}/unused-userinfo", upstream.url),
        )))
        .unwrap();
    let gateway = Gateway::load(registry, store, Settings::default()).unwrap();
    for path in ["/v1/chat/completions", "/v1/responses", "/v1/messages"] {
        for stream in [false, true] {
            let (status, _, text) = call(&gateway, path, body(path, stream)).await;
            assert_eq!(status, StatusCode::OK, "{path}: {text}");
            assert!(text.contains("hello"), "{path}: {text}");
            assert!(!text.contains("event: error"), "{path}: {text}");
        }
    }
}
