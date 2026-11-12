use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use proxi::auth::oauth::{Authorization, Login};
use proxi::auth::{Credentials, Secret};
use proxi::providers::{GeminiOAuth, Operation, Provider, Request};
use serde_json::{Value, json};

#[derive(Default)]
struct Calls {
    token: AtomicUsize,
    load: AtomicUsize,
    onboard: AtomicUsize,
    models: AtomicUsize,
}

async fn mock(assigned_project: bool, free_tier: bool) -> (GeminiOAuth, Arc<Calls>, tokio::task::JoinHandle<()>) {
    let calls = Arc::new(Calls::default());
    let app = Router::new()
        .route(
            "/token",
            post(|State(calls): State<Arc<Calls>>, Form(form): Form<HashMap<String, String>>| async move {
                assert_eq!(
                    form["client_id"],
                    "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com"
                );
                assert_eq!(form["client_secret"], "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");
                calls.token.fetch_add(1, Ordering::SeqCst);
                if form["grant_type"] == "authorization_code" {
                    assert_eq!(form["code"], "code");
                    assert_eq!(form["code_verifier"], "verifier");
                    Json(json!({"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600}))
                } else {
                    assert_eq!(form["refresh_token"], "old-refresh");
                    Json(json!({"access_token":"refreshed-access","expires_in":3600}))
                }
            }),
        )
        .route(
            "/userinfo",
            get(|headers: HeaderMap| async move {
                assert!(headers["authorization"].to_str().unwrap().starts_with("Bearer "));
                Json(json!({"email":"user@example.test"}))
            }),
        )
        .route(
            "/v1internal:loadCodeAssist",
            post(move |State(calls): State<Arc<Calls>>, headers: HeaderMap, Json(body): Json<Value>| async move {
                assert!(headers["authorization"].to_str().unwrap().starts_with("Bearer "));
                assert_eq!(body["metadata"]["ideType"], "ANTIGRAVITY");
                calls.load.fetch_add(1, Ordering::SeqCst);
                if assigned_project {
                    Json(json!({"cloudaicompanionProject":"managed-project","currentTier":{"id":"free-tier"}}))
                } else if free_tier {
                    Json(json!({"allowedTiers":[{"id":"free-tier","isDefault":true}]}))
                } else {
                    Json(json!({"allowedTiers":[{"id":"standard-tier","isDefault":true}]}))
                }
            }),
        )
        .route(
            "/v1internal:onboardUser",
            post(|State(calls): State<Arc<Calls>>, Json(body): Json<Value>| async move {
                assert_eq!(body["tier_id"], "free-tier");
                calls.onboard.fetch_add(1, Ordering::SeqCst);
                Json(json!({"done":true,"response":{"cloudaicompanionProject":{"id":"free-project"}}}))
            }),
        )
        .route(
            "/v1internal:fetchAvailableModels",
            post(|State(calls): State<Arc<Calls>>, Json(body): Json<Value>| async move {
                assert!(body["project"].as_str().is_some());
                calls.models.fetch_add(1, Ordering::SeqCst);
                Json(json!({"models":{"gemini-3-flash":{"displayName":"Gemini 3 Flash"},
                "claude-sonnet-4":{"displayName":"Claude"}}}))
            }),
        )
        .with_state(calls.clone());
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = format!("http://{address}");
    (GeminiOAuth::with_endpoints(&base, format!("{base}/token"), format!("{base}/userinfo")), calls, task)
}

#[tokio::test]
async fn exchange_discovers_project_and_wraps_generation() {
    let (provider, calls, server) = mock(true, true).await;
    let login = Login::new(&provider.oauth().unwrap()).unwrap();
    let url = url::Url::parse(&login.url).unwrap();
    let query = url.query_pairs().collect::<HashMap<_, _>>();
    assert_eq!(query["access_type"], "offline");
    assert_eq!(query["prompt"], "consent");
    assert_eq!(query["code_challenge_method"], "S256");
    assert!(query["scope"].split(' ').any(|scope| scope == "https://www.googleapis.com/auth/aicode"));
    let client = wreq::Client::new();
    let credentials = provider
        .exchange(&client, &Authorization { code: "code".into(), client_id: None }, "verifier", "state")
        .await
        .unwrap();
    assert_eq!(credentials.email.as_deref(), Some("user@example.test"));
    assert_eq!(credentials.project_id.as_deref(), Some("managed-project"));
    assert_eq!(calls.onboard.load(Ordering::SeqCst), 0);
    let body = json!({"contents":[{"role":"user","parts":[{"text":"Hello"}]}],
        "generationConfig":{"temperature":0.3,"maxOutputTokens":1024},"safetySettings":[{"category":"x"}]});
    let prepared = provider
        .prepare(
            Request {
                model: "gemini-3-flash",
                headers: &HeaderMap::new(),
                body,
                stream: true,
                operation: Operation::Generate,
                session_id: "session",
                native: false,
            },
            &credentials,
        )
        .unwrap();
    assert!(prepared.url.ends_with("/v1internal:streamGenerateContent?alt=sse"));
    assert_eq!(prepared.body["project"], "managed-project");
    assert_eq!(prepared.body["request"]["contents"][0]["parts"][0]["text"], "Hello");
    assert_eq!(prepared.body["request"]["generationConfig"]["temperature"], 0.3);
    assert!(prepared.body["request"]["generationConfig"].get("maxOutputTokens").is_none());
    assert!(prepared.body["request"].get("safetySettings").is_none());
    assert_eq!(prepared.body["request"]["sessionId"], "session");
    assert_eq!(prepared.headers["authorization"], "Bearer new-access");
    assert!(prepared.headers["authorization"].is_sensitive());
    let unwrapped = provider
        .output(Operation::Generate, json!({"response":{"candidates":[]}}), "gemini-3-flash", &json!({}))
        .unwrap();
    assert_eq!(unwrapped, json!({"candidates":[]}));
    let count =
        provider.output(Operation::CountTokens, json!({"totalTokens":17}), "gemini-3-flash", &json!({})).unwrap();
    assert_eq!(count, json!({"input_tokens":17}));
    let models = provider.list_models(&client, &credentials).await.unwrap().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["id"], "gemini-3-flash");
    server.abort();
}

#[tokio::test]
async fn refresh_keeps_token_and_project_and_free_onboarding_only() {
    let (provider, calls, server) = mock(false, true).await;
    let client = wreq::Client::new();
    let old = Credentials {
        access_token: Secret::new("old-access"),
        refresh_token: Some(Secret::new("old-refresh")),
        ..Credentials::default()
    };
    let updated = provider.refresh(&client, &old, true).await.unwrap();
    assert_eq!(updated.access_token.expose(), "refreshed-access");
    assert_eq!(updated.refresh_token.as_ref().unwrap().expose(), "old-refresh");
    assert_eq!(updated.project_id.as_deref(), Some("free-project"));
    assert_eq!(calls.onboard.load(Ordering::SeqCst), 1);
    let again = provider.refresh(&client, &updated, false).await.unwrap();
    assert_eq!(again.project_id, updated.project_id);
    assert_eq!(calls.load.load(Ordering::SeqCst), 1);
    assert_eq!(calls.token.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn paid_only_tier_never_starts_onboarding() {
    let (provider, calls, server) = mock(false, false).await;
    let credentials = Credentials { access_token: Secret::new("access"), ..Credentials::default() };
    let error = provider.refresh(&wreq::Client::new(), &credentials, false).await.unwrap_err();
    assert!(error.to_string().contains("no free Code Assist tier"));
    assert_eq!(calls.onboard.load(Ordering::SeqCst), 0);
    let old = Credentials {
        access_token: Secret::new("old-access"),
        refresh_token: Some(Secret::new("old-refresh")),
        ..Credentials::default()
    };
    let updated = provider.refresh(&wreq::Client::new(), &old, true).await.unwrap();
    assert_eq!(updated.access_token.expose(), "refreshed-access");
    assert_eq!(updated.refresh_token.as_ref().unwrap().expose(), "old-refresh");
    assert!(updated.project_id.is_none());
    assert_eq!(calls.onboard.load(Ordering::SeqCst), 0);
    server.abort();
}

#[test]
fn import_accepts_only_antigravity_credentials() {
    let provider = GeminiOAuth::default();
    assert!(provider.import_credentials(json!({"access_token":"openai","refresh_token":"other"})).is_err());
    assert!(provider.import_credentials(json!({"type":"openai-oauth","access_token":"openai"})).is_err());
    let credentials = provider
        .import_credentials(json!({"type":"antigravity","access_token":"google",
        "refresh_token":"refresh","project_id":"project","email":"user@example.test"}))
        .unwrap();
    assert_eq!(credentials.project_id.as_deref(), Some("project"));
    let home = tempfile::tempdir().unwrap();
    let store = proxi::auth::Store::new(home.path());
    store.insert("gemini-oauth", credentials, Some("first")).unwrap();
    let second = provider
        .import_credentials(json!({"type":"antigravity","access_token":"different",
        "refresh_token":"different-refresh","project_id":"project","email":"USER@example.test"}))
        .unwrap();
    assert_eq!(store.holding("gemini-oauth", &second, None).unwrap().unwrap().id, "first");
}

#[test]
fn private_tool_and_response_schemas_are_cleaned_without_changing_literal_data() {
    let provider = GeminiOAuth::default();
    let credentials = Credentials {
        access_token: Secret::new("access"),
        project_id: Some("project".into()),
        ..Credentials::default()
    };
    let body = json!({
        "contents":[{"role":"user","parts":[{"functionResponse":{"name":"lookup","response":{
            "title":"literal title","default":"literal default"}}}]}],
        "tools":[{"functionDeclarations":[{"name":"lookup","parametersJsonSchema":{
            "$defs":{"Choice":{"type":"string","enum":["red","blue"],"minLength":2}},
            "type":"object","properties":{
                "title":{"$ref":"#/$defs/Choice"},
                "default":{"type":["integer","null"],"default":4},
                "settings":{"type":"object","properties":{"$defs":{"type":"string"}},"additionalProperties":false}
            },"required":["title","default"]}}]}],
        "generationConfig":{"responseMimeType":"application/json","responseJsonSchema":{
            "type":"object","properties":{"score":{"type":"number","enum":[1,2]},
                "label":{"type":["string","null"],"pattern":"[a-z]+"}},
            "additionalProperties":false}}
    });
    let prepared = provider
        .prepare(
            Request {
                model: "gemini-3-flash",
                headers: &HeaderMap::new(),
                body,
                stream: false,
                operation: Operation::Generate,
                session_id: "s",
                native: false,
            },
            &credentials,
        )
        .unwrap();
    let request = &prepared.body["request"];
    assert_eq!(request["contents"][0]["parts"][0]["functionResponse"]["response"]["title"], "literal title");
    assert_eq!(request["contents"][0]["parts"][0]["functionResponse"]["response"]["default"], "literal default");
    let declaration = &request["tools"][0]["functionDeclarations"][0];
    assert!(declaration.get("parametersJsonSchema").is_none());
    assert_eq!(declaration["parameters"]["properties"]["title"]["type"], "string");
    assert!(
        declaration["parameters"]["properties"]["title"]["description"]
            .as_str()
            .unwrap()
            .contains("Allowed: red, blue")
    );
    assert_eq!(declaration["parameters"]["properties"]["default"]["type"], "integer");
    assert_eq!(declaration["parameters"]["properties"]["default"]["nullable"], true);
    assert!(declaration["parameters"]["properties"]["default"]["description"].as_str().unwrap().contains("default: 4"));
    assert_eq!(declaration["parameters"]["properties"]["settings"]["properties"]["$defs"]["type"], "string");
    assert!(
        declaration["parameters"]["properties"]["settings"]["description"]
            .as_str()
            .unwrap()
            .contains("No extra properties")
    );
    assert_eq!(declaration["parameters"]["required"], json!(["title", "default"]));
    let output = &request["generationConfig"]["responseSchema"];
    assert!(request["generationConfig"].get("responseJsonSchema").is_none());
    assert_eq!(output["additionalProperties"], false);
    assert_eq!(output["properties"]["score"]["type"], "number");
    assert_eq!(output["properties"]["score"]["enum"], json!(["1", "2"]));
    assert_eq!(output["properties"]["label"]["nullable"], true);
    assert!(output["properties"]["label"]["description"].as_str().unwrap().contains("pattern: [a-z]+"));
}

#[test]
fn private_count_drops_generation_only_fields() {
    let provider = GeminiOAuth::default();
    let credentials = Credentials {
        access_token: Secret::new("access"),
        project_id: Some("project".into()),
        ..Credentials::default()
    };
    let body = json!({"contents":[{"role":"user","parts":[{"text":"hello"}]}],
        "systemInstruction":{"parts":[{"text":"be brief"}]},"tools":[{"functionDeclarations":[]}],
        "safetySettings":[],"toolConfig":{},"labels":{"a":"b"},"sessionId":"old"});
    let prepared = provider
        .prepare(
            Request {
                model: "gemini-3-flash",
                headers: &HeaderMap::new(),
                body,
                stream: false,
                operation: Operation::CountTokens,
                session_id: "s",
                native: false,
            },
            &credentials,
        )
        .unwrap();
    let inner = &prepared.body["request"];
    for key in ["safetySettings", "toolConfig", "labels", "sessionId"] {
        assert!(inner.get(key).is_none(), "{key}");
    }
    assert_eq!(inner["systemInstruction"]["parts"][0]["text"], "be brief");
    assert!(inner["tools"].is_array());
    assert!(prepared.body.get("project").is_none());
    assert!(prepared.body.get("model").is_none());
}

#[test]
fn private_image_models_use_the_image_generation_envelope() {
    let provider = GeminiOAuth::default();
    let credentials =
        Credentials { access_token: Secret::new("fake"), project_id: Some("project".into()), ..Default::default() };
    let prepared = provider
        .prepare(
            Request {
                model: "gemini-2.5-flash-image",
                headers: &HeaderMap::new(),
                body: json!({"contents":[{"role":"user","parts":[{"text":"a mountain"}]}]}),
                stream: true,
                operation: Operation::Generate,
                session_id: "session",
                native: false,
            },
            &credentials,
        )
        .unwrap();
    assert_eq!(prepared.body["requestType"], "image_gen");
    let id = prepared.body["requestId"].as_str().unwrap();
    assert!(id.starts_with("image_gen/") && id.ends_with("/12"));
    assert!(prepared.body.get("allowedCreditTypes").is_none());
}
