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

/// Sends two streaming requests and returns the keys the upstream saw, in order.
async fn keys_after_two_requests(gateway: &Arc<Gateway>, script: &Script) -> Vec<String> {
    for _ in 0..2 {
        let (status, _, text) = call(gateway, "/v1/responses", body("/v1/responses", true)).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(text.contains("hello") && !text.contains("event: error"), "{text}");
    }
    script.received.lock().unwrap().iter().map(|(key, _, _)| key.clone()).collect()
}

#[tokio::test]
async fn a_model_turn_with_no_output_moves_to_another_account_without_cooling_this_one() {
    // Reference: CLIProxyAPI f2efe2c4, cf07c78a, 7e82d0d1.
    let empty =
        || vec![json!({"candidates":[{"content":{"role":"model","parts":[{"text":"","thoughtSignature":"sig"}]}}]})];
    let malformed =
        |reason: &'static str| vec![json!({"candidates":[{"finishReason":reason}],"usageMetadata":usage()})];
    let cases = [
        empty(),
        malformed("MALFORMED_FUNCTION_CALL"),
        malformed("UNEXPECTED_TOOL_CALL"),
        malformed("MALFORMED_RESPONSE"),
        malformed("malformed_function_call"),
        vec![
            json!({"candidates":[{"content":{"parts":[]}},{"finishReason":"MALFORMED_RESPONSE"}],"usageMetadata":usage()}),
        ],
        vec![
            json!({"candidates":[{"content":{"parts":[{"text":"\n"},{"functionCall":{}},{"inlineData":{}}]}}]}),
            json!({"candidates":[{"finishReason":"MALFORMED_FUNCTION_CALL"}],"usageMetadata":usage()}),
        ],
    ];
    for first in cases {
        let (gateway, _server, _dir, script) =
            fixture(&["a", "b"], move |key, _, _| if key == "b" { events(&[answer()]) } else { events(&first) }).await;
        // The empty account stays first in line, so each request tries it again.
        assert_eq!(keys_after_two_requests(&gateway, &script).await, ["a", "b", "a", "b"]);
    }
}

#[tokio::test]
async fn a_json_reply_with_no_output_moves_to_another_account_without_cooling_this_one() {
    // The marker must reach classification from a complete body, not only from a stream.
    let (gateway, _server, _dir, script) = fixture(&["a", "b"], |key, _, _| {
        if key == "b" {
            return events(&[answer()]);
        }
        Json(json!({"candidates":[{"finishReason":"malformed_response"}],"usageMetadata":usage()})).into_response()
    })
    .await;
    assert_eq!(keys_after_two_requests(&gateway, &script).await, ["a", "b", "a", "b"]);
}

fn abnormal(thought: bool) -> Response {
    let parts = if thought { json!([{"text":"thinking","thought":true}]) } else { json!([]) };
    events(&[json!({"candidates":[{"content":{"parts":parts},
        "finishReason":"MALFORMED_RESPONSE","finishMessage":"Malformed function call: bash("}],
        "usageMetadata":usage()})])
}

#[tokio::test]
async fn an_abnormal_finish_tells_the_client_what_gemini_said_and_is_not_retryable() {
    // The model fails the same way on a retry, so no client format may call it a server error.
    // Why: CLIProxyAPI answers 502 here, and clients that retry it spend the user's quota again.
    for thought in [true, false] {
        let (gateway, _server, _dir, script) = fixture(&["a"], move |_, _, _| abnormal(thought)).await;
        for path in ["/v1/responses", "/v1/messages", "/v1/chat/completions"] {
            for stream in [false, true] {
                let (status, _, text) = call(&gateway, path, body(path, stream)).await;
                let label = format!("{path} stream={stream} thought={thought}: {text}");
                assert!(text.contains("MALFORMED_RESPONSE: Malformed function call: bash("), "{label}");
                // A stream that sent thought text has already answered 200, with the error as an event.
                if !(stream && thought) {
                    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{label}");
                }
                assert!(text.contains("invalid_request_error"), "{label}");
                for retryable in ["server_error", "api_error", "502", "internal", "overloaded"] {
                    assert!(!text.contains(retryable), "{retryable} in {label}");
                }
            }
        }
        // The only account is tried once per request, with no pause and retry.
        assert_eq!(script.received.lock().unwrap().len(), 6);
    }
}

#[tokio::test]
async fn a_real_bad_gateway_cools_the_account() {
    // Only the zero-output failure is exempt. Reference: CLIProxyAPI 7e82d0d1.
    let (gateway, _server, _dir, script) = fixture(&["a", "b"], |key, _, _| {
        if key == "b" {
            return events(&[answer()]);
        }
        (StatusCode::BAD_GATEWAY, "<html>502 Bad Gateway</html>").into_response()
    })
    .await;
    assert_eq!(keys_after_two_requests(&gateway, &script).await, ["a", "b", "b"]);
}

#[tokio::test]
async fn a_cut_short_answer_ends_normally_after_output() {
    // Reference: CLIProxyAPI cf07c78a.
    let (gateway, _server, _dir, script) = fixture(&["a", "b"], |_, _, _| {
        events(&[
            json!({"candidates":[{"content":{"parts":[{"text":"partial answer"}]}}]}),
            json!({"candidates":[{"finishReason":"MALFORMED_FUNCTION_CALL"}],"usageMetadata":usage()}),
        ])
    })
    .await;
    for stream in [false, true] {
        let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", stream)).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(text.contains("partial answer") && !text.contains("event: error"), "{text}");
    }
    assert_eq!(script.received.lock().unwrap().len(), 2);
}

fn terms_violation() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({"error":{"code":403,"status":"PERMISSION_DENIED","message":"suspended","details":[
            {"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"TOS_VIOLATION",
             "metadata":{"appeal_url":"https://appeal.invalid/form?token=secret"}}]}})),
    )
        .into_response()
}

#[tokio::test]
async fn a_terms_violation_keeps_the_account_out_of_rotation_until_its_login_changes() {
    // Reference: CLIProxyAPI 5a351d95, which disables the credential until a new login. Accounts are OAuth ones, so
    // proxi's own token refreshes can happen.
    #[derive(Clone, Default)]
    struct Upstream {
        /// The access token of each generation request.
        tokens: Arc<Mutex<Vec<String>>>,
        refreshes: Arc<std::sync::atomic::AtomicUsize>,
        /// Tokens that Google refuses as suspended.
        suspended: Arc<Mutex<Vec<String>>>,
    }
    let upstream = Upstream::default();
    upstream.suspended.lock().unwrap().extend(["a-token".to_string(), "a-refreshed".to_string()]);
    let routes = Router::new()
        .route(
            "/token",
            post(|State(upstream): State<Upstream>, axum::extract::Form(form): axum::extract::Form<std::collections::HashMap<String, String>>| async move {
                upstream.refreshes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let account = form["refresh_token"].split('-').nth(1).unwrap().to_string();
                // The refresh token rotates, as some providers' do. That does not change who is signed in.
                Json(json!({"access_token":format!("{account}-refreshed"),
                    "refresh_token":format!("refresh-{account}-rotated"),"expires_in":3600}))
            }),
        )
        .route(
            "/v1internal:streamGenerateContent",
            post(|State(upstream): State<Upstream>, headers: HeaderMap| async move {
                let token = headers["authorization"].to_str().unwrap().trim_start_matches("Bearer ").to_string();
                upstream.tokens.lock().unwrap().push(token.clone());
                if upstream.suspended.lock().unwrap().contains(&token) {
                    return terms_violation();
                }
                events(&[json!({"response":answer()})])
            }),
        )
        .with_state(upstream.clone());
    let server = serve(routes).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    let login = |name: &str, token: &str, refresh: &str| {
        let credentials = Credentials {
            access_token: proxi::auth::Secret::new(token),
            refresh_token: Some(proxi::auth::Secret::new(refresh)),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            project_id: Some("project".into()),
            email: Some(format!("{name}@example.invalid")),
            ..Credentials::default()
        };
        store.insert("gemini-oauth", credentials, Some(name)).unwrap();
    };
    login("a", "a-token", "refresh-a");
    login("b", "b-token", "refresh-b");
    let mut registry = Registry::default();
    registry
        .register(Arc::new(GeminiOAuth::with_endpoints(
            &server.url,
            format!("{}/token", server.url),
            format!("{}/userinfo", server.url),
        )))
        .unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[routing]\nstrategy = \"fill-first\"\n").unwrap();
    let config = proxi::config::Config::load(&path).unwrap();
    let gateway = Gateway::load(registry, store.clone(), Settings { config, ..Default::default() }).unwrap();
    let tokens = || upstream.tokens.lock().unwrap().clone();
    let ask = || call(&gateway, "/v1/responses", body("/v1/responses", false));

    let (status, headers, text) = ask().await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(!headers.contains_key("retry-after"));
    assert_eq!(tokens(), ["a-token", "b-token"]);

    // A refresh of the suspended account's access token, as routine upkeep makes, does not lift the suspension.
    let account = gateway.accounts().into_iter().find(|account| account.id == "a").unwrap();
    let (generation, login_before) = (account.generation(), account.login());
    account.credentials(&wreq::Client::new(), Some("a-token")).await.unwrap();
    assert_eq!(upstream.refreshes.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_ne!(account.generation(), generation);
    assert_eq!(account.login(), login_before);
    gateway.renew_tokens().await;
    for _ in 0..3 {
        assert_eq!(ask().await.0, StatusCode::OK);
    }
    assert_eq!(tokens(), ["a-token", "b-token", "b-token", "b-token", "b-token"]);

    // When the only account left is suspended too, no request is sent to either, no check is made later, and the
    // client is told to stop, not to wait.
    upstream.suspended.lock().unwrap().push("b-token".into());
    let (status, headers, text) = ask().await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert!(!headers.contains_key("retry-after"), "{headers:?}");
    let sent = tokens().len();
    let (status, headers, text) = ask().await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert!(text.contains("suspended"), "{text}");
    assert!(!headers.contains_key("retry-after") && !headers.contains_key("x-should-retry"), "{headers:?}");
    assert_eq!(tokens().len(), sent);

    // Signing in to the account again, which upkeep reads from the store, brings it back.
    store.remove("a").unwrap();
    login("a", "a2-token", "refresh-a2");
    gateway.renew_tokens().await;
    assert_eq!(account.login(), login_before + 1);
    let (status, _, text) = ask().await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(tokens().last().unwrap(), "a2-token");
}

#[tokio::test]
async fn a_terms_violation_for_a_replaced_login_does_not_suspend_the_new_one() {
    #[derive(Clone, Default)]
    struct Upstream {
        tokens: Arc<Mutex<Vec<String>>>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    let upstream = Upstream::default();
    let routes = Router::new()
        .route(
            "/v1internal:streamGenerateContent",
            post(|State(upstream): State<Upstream>, headers: HeaderMap| async move {
                let token = headers["authorization"].to_str().unwrap().trim_start_matches("Bearer ").to_string();
                upstream.tokens.lock().unwrap().push(token.clone());
                if token == "old-token" {
                    // The user signs in again while this request is in flight.
                    upstream.entered.notify_one();
                    upstream.release.notified().await;
                    return terms_violation();
                }
                events(&[json!({"response":answer()})])
            }),
        )
        .with_state(upstream.clone());
    let server = serve(routes).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    let login = |token: &str, refresh: &str| {
        let credentials = Credentials {
            access_token: proxi::auth::Secret::new(token),
            refresh_token: Some(proxi::auth::Secret::new(refresh)),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            project_id: Some("project".into()),
            email: Some("a@example.invalid".into()),
            ..Credentials::default()
        };
        store.insert("gemini-oauth", credentials, Some("a")).unwrap();
    };
    login("old-token", "refresh-old");
    let mut registry = Registry::default();
    registry
        .register(Arc::new(GeminiOAuth::with_endpoints(
            &server.url,
            format!("{}/token", server.url),
            format!("{}/userinfo", server.url),
        )))
        .unwrap();
    let gateway = Gateway::load(registry, store.clone(), Settings::default()).unwrap();
    let account = gateway.accounts().into_iter().find(|account| account.id == "a").unwrap();

    let pending = {
        let gateway = gateway.clone();
        tokio::spawn(async move { call(&gateway, "/v1/responses", body("/v1/responses", false)).await })
    };
    upstream.entered.notified().await;
    let before = account.login();
    store.remove("a").unwrap();
    login("new-token", "refresh-new");
    account.sync().await.unwrap();
    assert_eq!(account.login(), before + 1);
    upstream.release.notify_one();
    assert_eq!(pending.await.unwrap().0, StatusCode::FORBIDDEN);

    let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", false)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(upstream.tokens.lock().unwrap().last().unwrap(), "new-token");
}

#[tokio::test]
async fn antigravity_html_200_stream_and_invalid_count_tokens_fail_over() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let routes = Router::new()
        .route(
            "/v1internal:streamGenerateContent",
            post({
                let calls = calls.clone();
                move |headers: HeaderMap| {
                    let calls = calls.clone();
                    async move {
                        let token =
                            headers["authorization"].to_str().unwrap().trim_start_matches("Bearer ").to_string();
                        calls.lock().unwrap().push(format!("gen:{token}"));
                        if token == "a-token" {
                            return (
                                [("content-type", "text/event-stream")],
                                "data: <html><body>bad gateway</body></html>\n\n",
                            )
                                .into_response();
                        }
                        events(&[json!({"response":answer()})])
                    }
                }
            }),
        )
        .route(
            "/v1internal:countTokens",
            post({
                let calls = calls.clone();
                move |headers: HeaderMap| {
                    let calls = calls.clone();
                    async move {
                        let token =
                            headers["authorization"].to_str().unwrap().trim_start_matches("Bearer ").to_string();
                        calls.lock().unwrap().push(format!("count:{token}"));
                        if token == "a-token" {
                            return Json(json!({})).into_response();
                        }
                        Json(json!({"totalTokens": 42})).into_response()
                    }
                }
            }),
        );
    let server = serve(routes).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    for name in ["a", "b"] {
        let credentials = Credentials {
            access_token: proxi::auth::Secret::new(format!("{name}-token")),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            project_id: Some("project".into()),
            email: Some(format!("{name}@example.invalid")),
            ..Credentials::default()
        };
        store.insert("gemini-oauth", credentials, Some(name)).unwrap();
    }
    let mut registry = Registry::default();
    registry
        .register(Arc::new(GeminiOAuth::with_endpoints(
            &server.url,
            format!("{}/token", server.url),
            format!("{}/userinfo", server.url),
        )))
        .unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[routing]\nstrategy = \"fill-first\"\n").unwrap();
    let config = proxi::config::Config::load(&path).unwrap();
    let gateway = Gateway::load(registry, store, Settings { config, ..Default::default() }).unwrap();

    // Invalid HTTP 200 countTokens fails over from `a` to `b` cleanly.
    let count_body = json!({"model": "gemini-3-flash", "messages": [{"role": "user", "content": "hi"}]});
    let (status, _, text) = call(&gateway, "/v1/messages/count_tokens", count_body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["input_tokens"], 42);

    // Non-JSON HTML payload in an HTTP 200 SSE stream fails over before committing output.
    let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", true)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("\"delta\":\"hello\""), "{text}");
    assert_eq!(*calls.lock().unwrap(), ["count:a-token", "count:b-token", "gen:a-token", "gen:b-token"]);
}

#[tokio::test]
async fn native_gemini_stream_with_split_finish_reason_and_usage_ends_cleanly() {
    let (gateway, _server, _dir, _script) = fixture(&["key"], |_, _, _| {
        events(&[
            json!({"candidates":[{"content":{"role":"model","parts":[{"text":"hello"}]}}]}),
            json!({"candidates":[{"finishReason":"STOP"}]}),
            json!({"usageMetadata":usage()}),
        ])
    })
    .await;
    let request = json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]});
    let (status, _, text) = call(&gateway, "/v1beta/models/gemini-test:streamGenerateContent?alt=sse", request).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("hello"), "{text}");
    assert!(!text.contains("\"error\""), "native split finishReason/usage must not fail at EOF: {text}");
}

#[tokio::test]
async fn in_band_stream_errors_carry_their_status_and_fail_over_before_output() {
    // Reference: CLIProxyAPI 44c9b4e0, geminiInBandError.
    let cases = [
        (json!({"error":{"code":"503","message":"string code"}}), 503),
        (json!({"error":{"code":200,"status_code":503,"message":"proxy 503"}}), 503),
        (json!({"error":{"status":"RESOURCE_EXHAUSTED","message":"rate limited"}}), 429),
        (json!({"error":{"code":14,"status":"UNAVAILABLE","message":"rpc unavailable"}}), 503),
        (json!({"error":"upstream overloaded"}), 502),
        (json!({"response":{"error":{"code":400,"message":"bad request"}}}), 400),
        (json!([{"error":{"code":504,"message":"in an array"}}]), 504),
        (json!({"candidates":[],"error":{"code":503,"message":"empty candidates"}}), 503),
    ];
    for (frame, expected) in cases {
        let failing = frame.clone();
        let (gateway, _server, _dir, _) = fixture(&["a"], move |_, _, _| events(std::slice::from_ref(&failing))).await;
        let (status, _, text) = call(&gateway, "/v1/chat/completions", body("/v1/chat/completions", false)).await;
        assert_eq!(status.as_u16(), expected, "{frame}: {text}");

        let failing = frame.clone();
        let (gateway, _server, _dir, script) =
            fixture(
                &["a", "b"],
                move |key, _, _| {
                    if key == "b" { events(&[answer()]) } else { events(std::slice::from_ref(&failing)) }
                },
            )
            .await;
        let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", true)).await;
        let keys = script.received.lock().unwrap().iter().map(|(key, _, _)| key.clone()).collect::<Vec<_>>();
        // A request error is the same on every account, so it is not tried again.
        if expected == 400 {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{frame}: {text}");
            assert_eq!(keys, ["a"], "{frame}");
        } else {
            assert_eq!(status, StatusCode::OK, "{frame}: {text}");
            assert!(text.contains("hello") && !text.contains("event: error"), "{frame}: {text}");
            assert_eq!(keys, ["a", "b"], "{frame}");
        }
    }

    // After output the error ends the stream on its account, and a frame with candidates is output, not an error.
    let (gateway, _server, _dir, script) = fixture(&["a", "b"], |key, _, _| {
        if key == "b" {
            return events(&[answer()]);
        }
        events(&[
            json!({"error":null}),
            json!({"error":{"code":503},"candidates":[{"content":{"parts":[{"text":"partial "}]}}]}),
            json!({"error":"overloaded later"}),
        ])
    })
    .await;
    let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", true)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("partial") && text.contains("overloaded later"), "{text}");
    assert_eq!(script.received.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn snake_case_usage_and_continuation_markers_do_not_end_the_turn_early() {
    // Reference: CLIProxyAPI cc281aab and 3ef60518.
    let (gateway, _server, _dir, _) = fixture(&["a"], |_, _, _| {
        events(&[
            json!({"candidates":[{"content":{"parts":[{"text":"first "}]},"finishReason":"CONTINUATION"}],
                "usageMetadata":usage()}),
            json!({"candidates":[{"content":{"parts":[{"text":"second"}]},"finish_reason":"STOP"}],
                "usage_metadata":{"prompt_token_count":10,"candidates_token_count":3,"thoughts_token_count":2,
                    "cached_content_token_count":4}}),
        ])
    })
    .await;
    let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", false)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert!(text.contains("first ") && text.contains("second"), "{text}");
    assert_eq!(value["usage"]["input_tokens"], 10);
    assert_eq!(value["usage"]["output_tokens"], 5);

    // A turn left at CONTINUATION keeps the answer it has rather than failing at the close.
    let (gateway, _server, _dir, _) = fixture(&["a"], |_, _, _| {
        events(&[json!({"candidates":[{"content":{"parts":[{"text":"cut here"}]},"finishReason":"CONTINUATION"}],
            "usageMetadata":usage()})])
    })
    .await;
    for stream in [false, true] {
        let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", stream)).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(text.contains("cut here") && !text.contains("event: error"), "{text}");
    }
}

/// An Antigravity gateway whose accounts `a`, `b`, ... have tokens `a-token`, ... and refresh tokens, with a request
/// log. Returns the token endpoint's call count.
async fn antigravity(
    names: &[&str],
    generate: impl Fn(&str) -> Response + Clone + Send + Sync + 'static,
) -> (
    Arc<Gateway>,
    common::Server,
    tempfile::TempDir,
    proxi::observability::LogStore,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let refreshes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handler = |generate: Box<dyn Fn(&str) -> Response + Send + Sync>| {
        let generate = Arc::new(generate);
        post(move |headers: HeaderMap| {
            let generate = generate.clone();
            async move { generate(headers["authorization"].to_str().unwrap().trim_start_matches("Bearer ")) }
        })
    };
    let routes = Router::new()
        .route(
            "/token",
            post({
                let refreshes = refreshes.clone();
                move || {
                    refreshes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async { Json(json!({"access_token":"renewed","expires_in":3600})) }
                }
            }),
        )
        .route("/v1internal:streamGenerateContent", handler(Box::new(generate.clone())))
        .route("/v1internal:generateContent", handler(Box::new(generate)));
    let server = serve(routes).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    for name in names {
        let credentials = Credentials {
            access_token: proxi::auth::Secret::new(format!("{name}-token")),
            refresh_token: Some(proxi::auth::Secret::new(format!("refresh-{name}"))),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            project_id: Some("project".into()),
            email: Some(format!("{name}@example.invalid")),
            ..Credentials::default()
        };
        store.insert("gemini-oauth", credentials, Some(name)).unwrap();
    }
    let mut registry = Registry::default();
    registry
        .register(Arc::new(GeminiOAuth::with_endpoints(
            &server.url,
            format!("{}/token", server.url),
            format!("{}/userinfo", server.url),
        )))
        .unwrap();
    let logs = proxi::observability::LogStore::open(&dir.path().join("logs.sqlite"), &Default::default()).unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[routing]\nstrategy = \"fill-first\"\n").unwrap();
    let config = proxi::config::Config::load(&path).unwrap();
    let settings = Settings { config, logs: Some(logs.clone()), ..Default::default() };
    let gateway = Gateway::load(registry, store, settings).unwrap();
    (gateway, server, dir, logs, refreshes)
}

const APPEAL_TOKEN: &str = "plt-secret-8832";

fn suspension(in_band: bool) -> Response {
    let url = format!("https://support.google.com/appeal?plt={APPEAL_TOKEN}&hl=en");
    let error = json!({"error":{"code":403,"status":"PERMISSION_DENIED",
        "message":format!("This account is suspended. Appeal at {url}"),
        "details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"TOS_VIOLATION",
            "metadata":{"appeal_url":url}}]}});
    if in_band { events(&[error]) } else { (StatusCode::FORBIDDEN, Json(error)).into_response() }
}

/// No request record or attempt in the log holds the appeal token.
async fn log_is_clean(dir: &tempfile::TempDir, logs: &proxi::observability::LogStore) {
    logs.flush().await.unwrap();
    let db = proxi::observability::Database::open(&dir.path().join("logs.sqlite")).unwrap();
    let requests = db.requests(&proxi::observability::Filter { limit: 100, ..Default::default() }).unwrap();
    assert!(!requests.is_empty());
    for request in requests {
        let trace = db.trace(request["id"].as_str().unwrap()).unwrap();
        assert!(!format!("{request}{trace}").contains(APPEAL_TOKEN), "{trace}");
    }
}

#[tokio::test]
async fn a_terms_violation_on_the_last_account_is_a_final_403_with_a_redacted_appeal_link() {
    // Reference: CLIProxyAPI 7d3e9b88 and 1d5b7389.
    for in_band in [false, true] {
        // A healthy sibling still takes the request.
        let (gateway, _server, _dir, _, _) = antigravity(&["a", "b"], move |token| {
            if token == "a-token" { suspension(in_band) } else { events(&[json!({"response":answer()})]) }
        })
        .await;
        let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", false)).await;
        assert_eq!(status, StatusCode::OK, "{text}");

        for (path, request) in [
            ("/v1/responses", body("/v1/responses", in_band)),
            ("/v1/chat/completions", body("/v1/chat/completions", false)),
            ("/v1/messages", body("/v1/messages", false)),
            (
                "/v1beta/models/gemini-test:generateContent",
                json!({"contents":[{"role":"user","parts":[{"text":"question"}]}]}),
            ),
        ] {
            let (gateway, _server, dir, logs, refreshes) = antigravity(&["a"], move |_| suspension(in_band)).await;
            let (status, headers, text) = call(&gateway, path, request).await;
            let label = format!("{path} in_band={in_band}: {text}");
            assert_eq!(status, StatusCode::FORBIDDEN, "{label}");
            assert!(!headers.contains_key("retry-after"), "{label}");
            assert!(!text.contains(APPEAL_TOKEN), "{label}");
            assert!(text.contains("plt=[REDACTED]&hl=en"), "{label}");
            let value: Value = serde_json::from_str(&text).unwrap();
            if path.starts_with("/v1beta") {
                assert_eq!(value["error"]["details"][0]["reason"], "TOS_VIOLATION", "{label}");
            } else {
                assert_eq!(value["error"]["code"], "tos_violation", "{label}");
                assert_eq!(value["error"]["type"], "permission_error", "{label}");
                assert_eq!(value["error"]["retryable"], false, "{label}");
                assert_eq!(
                    value["error"]["appeal_url"], "https://support.google.com/appeal?plt=[REDACTED]&hl=en",
                    "{label}"
                );
            }
            assert_eq!(refreshes.load(std::sync::atomic::Ordering::SeqCst), 0);
            log_is_clean(&dir, &logs).await;
        }
    }

    // A Responses WebSocket, which Antigravity serves through the HTTP fallback, gets the same error frame.
    let (gateway, _server, _dir, _, _) = antigravity(&["a"], |_| suspension(false)).await;
    let proxy = serve(gateway.router()).await;
    let mut socket = common::connect(&proxy).await;
    common::send_event(&mut socket, json!({"type":"response.create","model":"gemini-test","input":"question"})).await;
    let frame = common::next_event(&mut socket).await;
    assert_eq!(frame["type"], "error", "{frame}");
    assert_eq!(frame["status"], 403, "{frame}");
    assert_eq!(frame["error"]["code"], "tos_violation", "{frame}");
    assert_eq!(frame["error"]["retryable"], false, "{frame}");
    assert!(!frame.to_string().contains(APPEAL_TOKEN), "{frame}");
}

#[tokio::test]
async fn a_policy_refusal_sent_as_401_never_refreshes_the_token() {
    // A suspended login stays suspended with a new token, so none is asked for. Reference: CLIProxyAPI 1d5b7389.
    let (gateway, _server, _dir, _, refreshes) = antigravity(&["a"], |_| {
        let error = json!({"error":{"code":401,"status":"UNAUTHENTICATED","message":"disabled","details":[
            {"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"USER_DISABLED"}]}});
        (StatusCode::UNAUTHORIZED, Json(error)).into_response()
    })
    .await;
    let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", false)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");
    assert_eq!(refreshes.load(std::sync::atomic::Ordering::SeqCst), 0);

    // An ordinary rejected token is still refreshed once.
    let (gateway, _server, _dir, _, refreshes) = antigravity(&["a"], |token| {
        if token == "renewed" {
            events(&[json!({"response":answer()})])
        } else {
            (StatusCode::UNAUTHORIZED, Json(json!({"error":{"code":401,"status":"UNAUTHENTICATED"}}))).into_response()
        }
    })
    .await;
    let (status, _, text) = call(&gateway, "/v1/responses", body("/v1/responses", false)).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(refreshes.load(std::sync::atomic::Ordering::SeqCst), 1);
}

fn not_found(in_band: bool) -> Response {
    let error = json!({"error":{"code":404,"message":"Requested entity was not found.","status":"NOT_FOUND"}});
    if in_band { events(&[error]) } else { (StatusCode::NOT_FOUND, Json(error)).into_response() }
}

#[tokio::test]
async fn a_generic_antigravity_404_is_asked_again_three_times_and_then_goes_to_another_account() {
    for (in_band, failures, asked) in
        [(false, 2, vec!["a"; 3]), (true, 2, vec!["a"; 3]), (false, 9, vec!["a", "a", "a", "a", "b"])]
    {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (gateway, _server, _dir, _logs, _refreshes) = antigravity(&["a", "b"], {
            let seen = seen.clone();
            move |token| {
                let mut seen = seen.lock().unwrap();
                seen.push(token.trim_end_matches("-token").to_string());
                if token == "a-token" && seen.len() <= failures {
                    return not_found(in_band);
                }
                events(&[json!({"response":answer()})])
            }
        })
        .await;
        let body =
            json!({"model":"gemini-test","max_tokens":20,"stream":true,"messages":[{"role":"user","content":"Hi"}]});
        let (status, _, text) = call(&gateway, "/v1/messages", body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(*seen.lock().unwrap(), asked);
        // Only an account that kept answering so rests, and the next request goes around it.
        seen.lock().unwrap().clear();
        call(&gateway, "/v1/messages", body).await;
        let next = seen.lock().unwrap()[0].clone();
        assert_eq!(next, if failures > 4 { "b" } else { "a" });
    }
}

#[tokio::test]
async fn a_compaction_summary_gemini_did_not_finish_is_an_error_and_not_repeated() {
    for (reason, accepted) in [(json!("STOP"), true), (json!("SAFETY"), false), (Value::Null, false)] {
        let (gateway, _server, _dir, script) = fixture(&["first", "second"], {
            let reason = reason.clone();
            move |_, _, _| {
                Json(json!({"candidates":[{"content":{"role":"model","parts":[{"text":"The summary"}]},
                    "finishReason":reason}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2}}))
                .into_response()
            }
        })
        .await;
        let body = json!({"model":"gemini-test","input":"Summarize this conversation"});
        let (status, _, text) = call(&gateway, "/v1/responses/compact", body).await;
        assert_eq!(status, if accepted { StatusCode::OK } else { StatusCode::BAD_GATEWAY }, "{reason}: {text}");
        assert_eq!(script.received.lock().unwrap().len(), 1, "{reason}");
    }
}

#[tokio::test]
async fn codex_can_compact_a_conversation_on_gemini_and_go_on_from_the_capsule() {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let (gateway, _server, _dir, _script) = fixture(&["only"], {
        let sent = sent.clone();
        move |_, _, body| {
            sent.lock().unwrap().push(body.clone());
            Json(answer()).into_response()
        }
    })
    .await;
    let tools = json!([{"type":"function","name":"look","parameters":{"type":"object","properties":{}}}]);
    let trigger = json!({"model":"gemini-test","stream":true,"tools":tools,
        "input":[{"role":"user","content":"history"},{"type":"compaction_trigger"}]});
    let (status, _, text) = call(&gateway, "/v1/responses", trigger).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let done = text.lines().rev().find_map(|line| line.strip_prefix("data: ")).unwrap();
    let done: Value = serde_json::from_str(done).unwrap();
    assert_eq!(done["type"], "response.completed", "{text}");
    let item = done["response"]["output"][0].clone();
    assert_eq!(item["type"], "compaction");
    // The summary calls no tools, and the last turn asks for it.
    let asked = sent.lock().unwrap()[0].clone();
    assert_eq!(asked["toolConfig"]["functionCallingConfig"]["mode"], "NONE", "{asked}");
    assert!(asked["contents"].as_array().unwrap().last().unwrap().to_string().contains("comprehensive summary"));

    let next = json!({"model":"gemini-test","input":[item, {"role":"user","content":"go on"}]});
    let (status, _, text) = call(&gateway, "/v1/responses", next).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(sent.lock().unwrap()[1].to_string().contains("Context summary from previous turns"));
}
