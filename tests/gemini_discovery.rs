//! Gemini discovery must expose the same reasoning controls that requests use.

mod common;

use std::sync::{Arc, Mutex};

use axum::extract::Path;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use common::{call, get_json, serve};
use proxi::auth::{Credentials, Store};
use proxi::providers::{GeminiApi, Registry};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};

#[tokio::test]
async fn discovered_gemini_capabilities_reach_clients_and_control_generation() {
    let received = Arc::new(Mutex::new(Vec::new()));
    let requests = received.clone();
    let upstream = serve(
        Router::new()
            .route(
                "/v1beta/models",
                get(|headers: HeaderMap| async move {
                    assert_eq!(headers["x-goog-api-key"], "fake-key");
                    let model = |id: &str, thinking| {
                        json!({"name":format!("models/{id}"),
                "displayName":id,"inputTokenLimit":1048576,"outputTokenLimit":65536,
                "supportedGenerationMethods":["generateContent"],"thinking":thinking})
                    };
                    let mut alias = model("gemini-pro-latest", true);
                    alias["baseModelId"] = "gemini-3.1-pro-preview".into();
                    Json(json!({"models":[model("gemini-2.5-pro", true), model("gemini-3.1-pro-preview", true),
                model("gemini-3.8-flash", true), model("gemini-3.6-no-thinking", false),
                model("gemini-future-thinking", true),alias]}))
                }),
            )
            .route(
                "/v1beta/models/{action}",
                post(move |Path(action): Path<String>, Json(body): Json<Value>| {
                    requests.lock().unwrap().push((action, body));
                    async {
                        Json(json!({"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}],
                "usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1}}))
                    }
                }),
            ),
    )
    .await;
    let home = tempfile::tempdir().unwrap();
    let store = Store::new(home.path().join("auth"));
    store.insert("gemini-api", Credentials::api_key("fake-key").unwrap(), Some("google")).unwrap();
    let mut registry = Registry::default();
    registry.register(Arc::new(GeminiApi::with_endpoint(format!("{}/v1beta", upstream.url)))).unwrap();
    let gateway = Gateway::load(registry, store, Settings::default()).unwrap();
    assert!(gateway.refresh_models().await.is_empty());
    let listed = get_json(&gateway, "/v1/models").await;
    let models = listed["data"].as_array().unwrap();
    assert_eq!(models.len(), 6);
    let entry = |id| models.iter().find(|model| model["id"] == id).unwrap();
    assert_eq!(entry("gemini-2.5-pro")["thinking"]["max"], 32768);
    assert_eq!(entry("gemini-2.5-pro")["thinking"]["levels"], json!([]));
    assert_eq!(entry("gemini-3.1-pro-preview")["thinking"]["levels"], json!(["low", "medium", "high"]));
    assert_eq!(entry("gemini-3.8-flash")["thinking"]["max"], 65535);
    assert_eq!(entry("gemini-3.8-flash")["context_length"], 1048576);
    assert_eq!(entry("gemini-3.6-no-thinking")["thinking"], false);
    assert_eq!(entry("gemini-future-thinking")["thinking"], true);
    assert_eq!(entry("gemini-pro-latest")["thinking"], entry("gemini-3.1-pro-preview")["thinking"]);

    for model in ["gemini-2.5-pro", "gemini-3.1-pro-preview", "gemini-3.6-no-thinking"] {
        let (status, _, text) = call(
            &gateway,
            "/v1/responses",
            json!({"model":model,"input":"hello","reasoning":{"effort":"max","summary":"auto"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{model}: {text}");
    }
    let received = received.lock().unwrap();
    let request = |id: &str| &received.iter().find(|(action, _)| action.starts_with(id)).unwrap().1;
    assert_eq!(request("gemini-2.5-pro")["generationConfig"]["thinkingConfig"]["thinkingBudget"], 32768);
    assert_eq!(request("gemini-3.1-pro-preview")["generationConfig"]["thinkingConfig"]["thinkingLevel"], "high");
    assert!(request("gemini-3.6-no-thinking")["generationConfig"].get("thinkingConfig").is_none());
}
