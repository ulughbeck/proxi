//! Gemini API clients, such as the Antigravity CLI with a Gemini API key, on proxi's `/v1beta` route.

mod common;

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use common::{events, request, send, serve, split};
use proxi::auth::{Credentials, Store};
use proxi::providers::{GeminiApi, GeminiOAuth, Registry};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};

type Received = Arc<Mutex<Vec<(String, Value)>>>;
type Reply = Arc<dyn Fn(&str) -> Response + Send + Sync>;

fn sse(values: &[Value]) -> Response {
    split(values.iter().map(|value| format!("data: {value}\n\n")).collect())
}

fn answer() -> Value {
    json!({"candidates":[{"content":{"role":"model","parts":[
        {"text":"thinking it over","thought":true,"thoughtSignature":"sig-thought"},
        {"text":"hello","thoughtSignature":"sig-text"}
    ]},"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":3,"thoughtsTokenCount":2,"cachedContentTokenCount":4}})
}

/// A conversation as the Antigravity CLI sends it: an earlier signed call, a function response, a tool, and a
/// reasoning level the CLI's effort control sets.
fn conversation() -> Value {
    json!({
        "contents":[
            {"role":"user","parts":[{"text":"read the file"}]},
            {"role":"model","parts":[{"functionCall":{"name":"read","args":{"path":"a.txt"}},"thoughtSignature":"sig-call"}]},
            {"role":"user","parts":[{"functionResponse":{"name":"read","response":{"output":"walnut"}}}]}
        ],
        "systemInstruction":{"parts":[{"text":"be brief"}]},
        "tools":[{"functionDeclarations":[{"name":"read","parametersJsonSchema":{"type":"object"}}]}],
        "generationConfig":{"thinkingConfig":{"includeThoughts":true,"thinkingLevel":"XHIGH"}}
    })
}

async fn api_key_gateway(
    config: &str,
    reply: impl Fn(&str) -> Response + Send + Sync + 'static,
) -> (Arc<Gateway>, common::Server, tempfile::TempDir, Received) {
    let received: Received = Default::default();
    let reply = Arc::new(reply);
    let upstream = serve(
        Router::new()
            .route(
                "/v1beta/models/{action}",
                post(|State((received, reply)): State<(Received, Reply)>,
                      Path(action): Path<String>,
                      headers: HeaderMap,
                      Json(body): Json<Value>| async move {
                    assert_eq!(headers["x-goog-api-key"], "upstream-key");
                    received.lock().unwrap().push((action.clone(), body));
                    reply(&action)
                }),
            )
            .route(
                "/v1beta/models",
                get(|| async {
                    Json(json!({"models":[{"name":"models/gemini-test","displayName":"Gemini Test",
                        "inputTokenLimit":1000,"outputTokenLimit":100,"supportedGenerationMethods":["generateContent"]}]}))
                }),
            )
            .with_state((received.clone(), reply as Reply)),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    store.insert("gemini-api", Credentials::api_key("upstream-key").unwrap(), Some("key")).unwrap();
    let mut registry = Registry::default();
    registry.register(Arc::new(GeminiApi::with_endpoint(format!("{}/v1beta", upstream.url)))).unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, config).unwrap();
    let config = proxi::config::Config::load(&path).unwrap();
    let gateway = Gateway::load(registry, store, Settings { config, ..Default::default() }).unwrap();
    (gateway, upstream, dir, received)
}

async fn generate(gateway: &Arc<Gateway>, action: &str, key: Option<&str>) -> (StatusCode, String) {
    let mut builder = request(&format!("/v1beta/models/gemini-test:{action}"));
    if let Some(key) = key {
        builder = builder.header("x-goog-api-key", key);
    }
    let (status, _, text) = send(gateway, builder.body(Body::from(conversation().to_string())).unwrap()).await;
    (status, text)
}

#[tokio::test]
async fn a_gemini_client_reaches_gemini_with_its_request_and_reply_unchanged() {
    let (gateway, _server, _dir, received) = api_key_gateway("", |action| {
        if action.ends_with(":streamGenerateContent") { sse(&[answer()]) } else { Json(answer()).into_response() }
    })
    .await;
    for action in ["streamGenerateContent", "generateContent"] {
        let (status, text) = generate(&gateway, action, None).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let reply = if action == "streamGenerateContent" {
            let chunks = events(&text);
            assert_eq!(chunks.len(), 1, "{text}");
            chunks[0].clone()
        } else {
            serde_json::from_str(&text).unwrap()
        };
        assert_eq!(reply, answer(), "{action}");
    }
    let received = received.lock().unwrap();
    assert_eq!(received.len(), 2);
    for (action, body) in &*received {
        assert!(action.starts_with("gemini-test:"), "{action}");
        // The route's own fields stay out of what Gemini receives; everything the client sent arrives as sent.
        assert!(body.get("model").is_none() && body.get("stream").is_none(), "{body}");
        for field in ["contents", "systemInstruction", "tools", "generationConfig"] {
            assert_eq!(body[field], conversation()[field], "{field}");
        }
    }
}

#[tokio::test]
async fn a_stream_answering_a_whole_response_request_is_rebuilt_with_its_signatures() {
    let (gateway, _server, _dir, _) = api_key_gateway("", |_| sse(&[answer()])).await;
    let (status, text) = generate(&gateway, "generateContent", None).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let reply: Value = serde_json::from_str(&text).unwrap();
    let candidate = &reply["candidates"][0];
    assert_eq!(
        candidate["content"]["parts"],
        json!([
            {"text":"thinking it over","thought":true,"thoughtSignature":"sig-thought"},
            {"text":"hello","thoughtSignature":"sig-text"}
        ])
    );
    assert_eq!(candidate["finishReason"], "STOP");
    let usage = &reply["usageMetadata"];
    assert_eq!((usage["promptTokenCount"].as_u64(), usage["cachedContentTokenCount"].as_u64()), (Some(10), Some(4)));
    assert_eq!((usage["candidatesTokenCount"].as_u64(), usage["thoughtsTokenCount"].as_u64()), (Some(3), Some(2)));
}

#[tokio::test]
async fn gemini_clients_sign_in_with_their_api_key_header_and_read_gemini_errors() {
    let (gateway, _server, _dir, _) = api_key_gateway("[keys]\nagy = \"client-key\"\n", |_| sse(&[answer()])).await;
    let (status, text) = generate(&gateway, "streamGenerateContent", Some("client-key")).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (status, text) = generate(&gateway, "streamGenerateContent", Some("wrong-key")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let error: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        (error["error"]["code"].as_u64(), error["error"]["status"].as_str()),
        (Some(401), Some("UNAUTHENTICATED"))
    );
    let (status, text) = generate(&gateway, "countTokens", Some("client-key")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
}

#[tokio::test]
async fn the_gemini_model_list_names_models_as_gemini_does() {
    let (gateway, _server, _dir, _) = api_key_gateway("", |_| sse(&[answer()])).await;
    assert!(gateway.refresh_models().await.is_empty());
    let list = common::get_json(&gateway, "/v1beta/models").await;
    let model = &list["models"][0];
    assert_eq!(model["name"], "models/gemini-test");
    assert_eq!(model["displayName"], "Gemini Test");
    assert_eq!((model["inputTokenLimit"].as_u64(), model["outputTokenLimit"].as_u64()), (Some(1000), Some(100)));
    assert!(model["supportedGenerationMethods"].as_array().unwrap().contains(&json!("streamGenerateContent")));
    assert_eq!(common::get_json(&gateway, "/v1beta/models/gemini-test").await, *model);
}

#[tokio::test]
async fn antigravity_replies_reach_a_gemini_client_without_their_wrapper() {
    // Antigravity ends a tool call at EOF with no finish reason. Reference: CLIProxyAPI antigravityNoFinishReasonSSE.
    let call = json!({"candidates":[{"content":{"role":"model","parts":[
        {"functionCall":{"name":"read","args":{"path":"b.txt"},"id":"call_1"},"thoughtSignature":"sig-next"}
    ]}}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":1}});
    let streamed = call.clone();
    let upstream = serve(
        Router::new()
            .route(
                "/v1internal:streamGenerateContent",
                post(move |Json(input): Json<Value>| {
                    let streamed = streamed.clone();
                    async move {
                        assert_eq!(input["model"], "gemini-test");
                        assert_eq!(input["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"], "XHIGH");
                        assert!(input["request"].get("stream").is_none());
                        sse(&[json!({"response":streamed})])
                    }
                }),
            )
            .route(
                "/v1internal:generateContent",
                post(|| async { Json(json!({"response":answer()})).into_response() }),
            ),
    )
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

    let (status, text) = generate(&gateway, "streamGenerateContent", None).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(!text.lines().any(|line| line.trim() == "data:"), "an empty frame reached the client: {text:?}");
    let chunks = events(&text);
    assert_eq!(chunks.len(), 1, "{text}");
    assert_eq!(chunks[0]["candidates"], call["candidates"]);

    let (status, text) = generate(&gateway, "generateContent", None).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), answer());
}

#[tokio::test]
async fn post_commit_gemini_stream_errors_emit_raw_google_rpc_json() {
    // First chunk commits output; stream then ends without finishReason, producing a post-commit break.
    let partial = json!({"candidates":[{"content":{"role":"model","parts":[{"text":"partial"}]}}]});
    let (gateway, _server, _dir, _) = api_key_gateway("", move |_| sse(std::slice::from_ref(&partial))).await;
    let (status, text) = generate(&gateway, "streamGenerateContent", None).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(!text.contains("event: error"), "Gemini SSE must not emit event: error: {text:?}");
    let raw_error = text.lines().find(|line| line.starts_with('{')).expect("expected raw Google RPC error JSON frame");
    let error: Value = serde_json::from_str(raw_error).unwrap();
    assert_eq!(error["error"]["code"], 502);
    assert_eq!(error["error"]["status"], "INTERNAL");
}
