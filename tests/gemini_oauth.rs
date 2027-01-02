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
    polls: AtomicUsize,
    models: AtomicUsize,
}

async fn mock(assigned_project: bool, free_tier: bool) -> (GeminiOAuth, Arc<Calls>, tokio::task::JoinHandle<()>) {
    let calls = Arc::new(Calls::default());
    let app = Router::new()
        .route(
            "/token",
            post(|State(calls): State<Arc<Calls>>, Form(form): Form<HashMap<String, String>>| async move {
                let unified = form["grant_type"] == "authorization_code" || form["refresh_token"] == "new-refresh";
                let expected = if unified {
                    GeminiOAuth::default().oauth().unwrap().client_id
                } else {
                    "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com".into()
                };
                assert_eq!(form["client_id"], expected);
                assert!(!form["client_secret"].is_empty());
                calls.token.fetch_add(1, Ordering::SeqCst);
                if form["grant_type"] == "authorization_code" {
                    assert_eq!(form["code"], "code");
                    assert_eq!(form["code_verifier"], "verifier");
                    Json(json!({"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600}))
                } else {
                    assert_eq!(form["refresh_token"], if unified { "new-refresh" } else { "old-refresh" });
                    // Only a Unified refresh names its scopes.
                    assert_eq!(form.contains_key("scope"), unified);
                    Json(json!({"access_token":if unified {"unified-access"} else {"refreshed-access"},"expires_in":3600}))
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
                if headers["authorization"] == "Bearer unified-access" {
                    assert_eq!(headers["x-aicode-account-track"], "consumer");
                } else {
                    assert!(!headers.contains_key("x-aicode-account-track"));
                }
                assert_eq!(body["metadata"]["ideType"], "ANTIGRAVITY");
                assert_eq!(body["mode"], "FULL_ELIGIBILITY_CHECK");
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
            post(|State(calls): State<Arc<Calls>>, headers: HeaderMap, Json(body): Json<Value>| async move {
                // The Hub's own body and user agent, posted once and then polled.
                assert_eq!(body, json!({"tierId":"free-tier","metadata":{"ideType":"ANTIGRAVITY"}}));
                let agent = headers["user-agent"].to_str().unwrap();
                assert!(agent.starts_with("antigravity/hub/") && agent.ends_with(')'), "{agent}");
                calls.onboard.fetch_add(1, Ordering::SeqCst);
                Json(json!({"name":"operations/onboard-1","done":false}))
            }),
        )
        .route(
            "/v1internal/operations/onboard-1",
            get(|State(calls): State<Arc<Calls>>, headers: HeaderMap| async move {
                assert!(headers["authorization"].to_str().unwrap().starts_with("Bearer "));
                assert_eq!(headers.contains_key("x-aicode-account-track"),headers["authorization"]=="Bearer unified-access");
                // The project comes as a resource name, and the placeholder before it names no project.
                let polls = calls.polls.fetch_add(1, Ordering::SeqCst);
                if polls == 0 {
                    Json(json!({"name":"operations/onboard-1","done":false}))
                } else {
                    Json(json!({"name":"operations/onboard-1","done":true,"response":{
                        "cloudaicompanionProject":{"id":"default-cli-project"},"project":"projects/free-project"}}))
                }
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
        .route(
            "/v1internal:retrieveUserQuotaSummary",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(body["project"], "project");
                assert!(headers["user-agent"].to_str().unwrap().starts_with("antigravity/hub/2.43.1 "));
                Json(json!({"groups":[
                    {"displayName":"Claude and GPT Models","buckets":[
                        {"bucketId":"claude-weekly","window":"weekly","remainingFraction":0.0,
                            "resetTime":"2030-01-02T00:00:00Z"}]},
                    {"displayName":"Gemini Models","buckets":[
                        {"bucketId":"gemini-five-hour","window":"5h","remainingFraction":0.75,
                            "resetTime":"2030-01-01T05:00:00Z"},
                        {"bucket_id":"gemini-weekly","window":"weekly","remaining_fraction":"40%"},
                        {"bucketId":"gemini-other","window":"monthly","remainingFraction":0.1}]}]}))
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
    let imported = provider
        .import_credentials(json!({"type":"antigravity","access_token":"fake","oauth_client":"unified"}))
        .unwrap();
    assert_eq!(imported.client_id.as_deref(), Some(query["client_id"].as_ref()));
    assert_eq!(query["prompt"], "consent");
    assert_eq!(query["code_challenge_method"], "S256");
    assert_eq!(query["scope"], "https://www.googleapis.com/auth/flexible-api");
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
                client_session: true,
                native: false,
                listed: &[],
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
    let session = prepared.body["request"]["sessionId"].as_str().unwrap();
    session.parse::<i64>().unwrap();
    assert_eq!(prepared.headers["authorization"], "Bearer unified-access");
    assert_eq!(prepared.headers["x-aicode-account-track"], "consumer");
    assert_eq!(calls.token.load(Ordering::SeqCst), 2);
    assert_eq!(credentials.client_id.as_deref(), Some(query["client_id"].as_ref()));
    let renewed = provider.refresh(&client, &credentials, true).await.unwrap();
    assert_eq!(renewed.client_id, credentials.client_id);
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
async fn unified_sign_in_tracks_the_free_onboarding_operation() {
    let (provider, calls, server) = mock(false, true).await;
    let credentials = provider
        .exchange(&wreq::Client::new(), &Authorization { code: "code".into(), client_id: None }, "verifier", "state")
        .await
        .unwrap();
    assert_eq!(credentials.project_id.as_deref(), Some("free-project"));
    assert_eq!(calls.polls.load(Ordering::SeqCst), 2);
    server.abort();
}

/// Reference: CLIProxyAPI 2ce2c934c. An organization may refuse the `aicode` scope, and a business account never asks.
#[tokio::test]
async fn a_unified_refresh_drops_the_aicode_scope_when_policy_refuses_it() {
    const AICODE: &str = "https://www.googleapis.com/auth/aicode";
    let asked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = asked.clone();
    let app = Router::new().route(
        "/token",
        post(move |Form(form): Form<HashMap<String, String>>| async move {
            let scope = form["scope"].clone();
            let refused = match form["refresh_token"].as_str() {
                "dead" => Some("invalid_grant"),
                _ => scope.contains(AICODE).then_some("admin_policy_enforced"),
            };
            seen.lock().unwrap().push(scope);
            match refused {
                Some(code) => (axum::http::StatusCode::BAD_REQUEST, Json(json!({"error":code}))),
                None => (axum::http::StatusCode::OK, Json(json!({"access_token":"narrow","expires_in":3600}))),
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let provider = GeminiOAuth::with_endpoints(&base, format!("{base}/token"), format!("{base}/userinfo"));
    let account = |refresh: &str, track: &str| {
        provider
            .import_credentials(json!({"type":"antigravity","access_token":"old","refresh_token":refresh,
            "oauth_client":"unified","account_track":track,"project_id":"project","email":"user@example.test"}))
            .unwrap()
    };
    let client = wreq::Client::new();
    let refreshed = provider.refresh(&client, &account("live", "consumer"), true).await.unwrap();
    assert_eq!(refreshed.access_token.expose(), "narrow");
    assert!(refreshed.account_track.is_none());
    let business = provider.refresh(&client, &account("live", "Business"), true).await.unwrap();
    assert_eq!(business.account_track.as_deref(), Some("business"));
    // A refresh token that no longer works is not a refused scope, so it is sent once.
    assert!(provider.refresh(&client, &account("dead", "consumer"), true).await.is_err());
    server.abort();
    let scopes = asked.lock().unwrap().clone();
    assert_eq!(scopes.iter().map(|scope| scope.contains(AICODE)).collect::<Vec<_>>(), [true, false, false, true]);
    assert!(scopes.iter().all(|scope| scope.contains("auth/cloud-platform ")));

    let body = json!({"contents":[{"role":"user","parts":[{"text":"Hello"}]}]});
    let prepared = provider
        .prepare(
            Request {
                model: "gemini-3-flash",
                headers: &HeaderMap::new(),
                body,
                stream: false,
                operation: Operation::Generate,
                session_id: "session",
                client_session: true,
                native: false,
                listed: &[],
            },
            &business,
        )
        .unwrap();
    assert_eq!(prepared.headers["x-aicode-account-track"], "business");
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
    assert_eq!(calls.polls.load(Ordering::SeqCst), 2);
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
                client_session: true,
                native: false,
                listed: &[],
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
                client_session: true,
                native: false,
                listed: &[],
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
    assert_eq!(inner["model"], "models/gemini-3-flash");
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
                client_session: true,
                native: false,
                listed: &[],
            },
            &credentials,
        )
        .unwrap();
    assert_eq!(prepared.body["requestType"], "image_gen");
    let id = prepared.body["requestId"].as_str().unwrap();
    assert!(id.starts_with("image_gen/") && id.ends_with("/12"));
    assert!(prepared.body.get("allowedCreditTypes").is_none());
    // An image request carries a session only when the client sent one.
    assert!(prepared.body["request"].get("sessionId").is_none());
}

#[test]
fn private_session_ids_are_scoped_to_the_account() {
    let provider = GeminiOAuth::default();
    let account = |email: &str| Credentials {
        access_token: Secret::new("fake"),
        project_id: Some("project".into()),
        account_id: Some(email.into()),
        ..Default::default()
    };
    let session = |body: Value, client_session: bool, credentials: &Credentials| {
        let prepared = provider
            .prepare(
                Request {
                    model: "gemini-3-flash",
                    headers: &HeaderMap::new(),
                    body,
                    stream: true,
                    operation: Operation::Generate,
                    session_id: "client-session",
                    client_session,
                    native: false,
                    listed: &[],
                },
                credentials,
            )
            .unwrap();
        prepared.body["request"]["sessionId"].as_str().unwrap().to_string()
    };
    let (first, second) = (account("a@example.test"), account("b@example.test"));
    let turn = |text: &str| {
        json!({"contents":[{"role":"user","parts":[{"inlineData":{"mimeType":"image/png","data":"AA=="}},{"text":"Describe"}]},
            {"role":"model","parts":[{"text":"A cat"}]},{"role":"user","parts":[{"text":text}]}]})
    };

    // A client session keeps its ID on one account and gets a new one on another.
    let named = session(turn("next"), true, &first);
    named.parse::<i64>().unwrap();
    assert_eq!(named, session(turn("later"), true, &first));
    assert_ne!(named, session(turn("next"), true, &second));

    // Without one, the first user text, past any image, keeps the ID stable across turns.
    let derived = session(turn("next"), false, &first);
    assert_eq!(derived, session(turn("later"), false, &first));
    assert_ne!(derived, session(turn("next"), false, &second));
    assert_ne!(derived, named);

    // A session the client set in the Gemini request is scoped to the account too.
    let with_id = || {
        let mut body = turn("next");
        body["sessionId"] = "-42".into();
        body
    };
    let explicit = session(with_id(), false, &first);
    assert_ne!(explicit, "-42");
    assert_eq!(explicit, session(with_id(), false, &first));
    assert_ne!(explicit, session(with_id(), false, &second));
    assert_ne!(explicit, derived);

    // IDs use the whole signed range, as the Hub's do.
    let ids: Vec<i64> = (0..32)
        .map(|n| {
            let mut body = turn("next");
            body["sessionId"] = n.to_string().into();
            session(body, false, &first).parse().unwrap()
        })
        .collect();
    assert!(ids.iter().any(|id| *id > 0) && ids.iter().any(|id| *id < 0));
}

#[tokio::test]
async fn quota_reads_only_the_gemini_group() {
    let (provider, _calls, task) = mock(true, true).await;
    let credentials =
        Credentials { access_token: Secret::new("fake"), project_id: Some("project".into()), ..Default::default() };
    let client = proxi::transport::client(provider.http_profile()).unwrap();
    let usage = provider.read_usage(&client, &credentials, None).await.unwrap().unwrap();
    task.abort();
    assert!(usage.observed.is_some());
    let windows: Vec<_> = usage.windows.iter().map(|window| (window.length.as_secs(), window.used)).collect();
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0].0, 5 * 3600);
    assert!((windows[0].1 - 0.25).abs() < 1e-9);
    assert_eq!(windows[1].0, 7 * 86_400);
    assert!((windows[1].1 - 0.6).abs() < 1e-9);
    assert_eq!(usage.windows[0].resets_at.to_rfc3339(), "2030-01-01T05:00:00+00:00");
    // The Claude and GPT group is exhausted, but proxi never sends those models to Antigravity.
    assert!(!usage.exhausted(chrono::Utc::now()));
}

#[test]
fn rate_limit_waits_come_from_the_body_details_message_or_header() {
    use proxi::providers::GeminiApi;
    use std::time::Duration;
    let mut header = HeaderMap::new();
    header.insert("retry-after", "30".parse().unwrap());
    let detailed = json!({"error":{"status":"RESOURCE_EXHAUSTED","message":"Please retry in 5s","details":[
        {"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"1m30s"}]}});
    let worded = json!([{"error":{"status":"RESOURCE_EXHAUSTED","message":"Quota exceeded. Please retry in 41.5s."}}]);
    let wait =
        |provider: &dyn Provider, headers: &HeaderMap, body: &Value| provider.classify(429, headers, body).retry_after;
    let (api, antigravity) = (GeminiApi::default(), GeminiOAuth::default());
    for provider in [&api as &dyn Provider, &antigravity] {
        assert_eq!(wait(provider, &header, &detailed), Some(Duration::from_secs(90)));
        assert_eq!(wait(provider, &HeaderMap::new(), &worded), Some(Duration::from_millis(41_500)));
    }
    // The public API trusts the header over the message, and Antigravity the message over the header.
    assert_eq!(wait(&api, &header, &worded), Some(Duration::from_secs(30)));
    assert_eq!(wait(&antigravity, &header, &worded), Some(Duration::from_millis(41_500)));
}

#[test]
fn the_antigravity_user_agent_names_the_release_and_its_changelist() {
    let credentials = Credentials {
        access_token: Secret::new("access"),
        project_id: Some("project".into()),
        ..Credentials::default()
    };
    let provider = GeminiOAuth::default();
    let prepared = provider
        .prepare(
            Request {
                model: "gemini-3-flash",
                headers: &HeaderMap::new(),
                body: json!({"contents":[{"role":"user","parts":[{"text":"hello"}]}]}),
                stream: false,
                operation: Operation::Generate,
                session_id: "s",
                client_session: true,
                native: false,
                listed: &[],
            },
            &credentials,
        )
        .unwrap();
    assert_eq!(
        prepared.headers["user-agent"],
        "antigravity/hub/2.43.1 (aidev_client; os_type=darwin; arch=arm64; cl=1051944599)"
    );
    assert_eq!(proxi::providers::ANTIGRAVITY_VERSION, "2.43.1");
    assert_eq!(provider.client_version().as_deref(), Some("2.43.1+1051944599"));
}

#[test]
fn antigravity_normalizes_system_instruction_and_function_response_output() {
    let credentials = Credentials {
        access_token: Secret::new("access"),
        project_id: Some("project".into()),
        ..Credentials::default()
    };
    let provider = GeminiOAuth::default();
    let body = json!({
        "systemInstruction": {"parts": [{"text": "first"}, {"text": ""}, {"text": "second"}]},
        "contents": [
            {"role": "user", "parts": [
                {"functionResponse": {"name": "read", "response": {"result": "hello"}}},
                {"functionResponse": {"name": "fail", "response": {"error": "boom"}}},
                {"functionResponse": {"name": "multi", "response": {"result": "a", "extra": 1}}}
            ]}
        ]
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
                client_session: true,
                native: false,
                listed: &[],
            },
            &credentials,
        )
        .unwrap();
    let inner = &prepared.body["request"];
    assert_eq!(inner["systemInstruction"], json!({"role": "user", "parts": [{"text": "first\n\nsecond"}]}));
    let parts = inner["contents"][0]["parts"].as_array().unwrap();
    assert_eq!(parts[0]["functionResponse"]["response"], json!({"output": "hello"}));
    assert_eq!(parts[1]["functionResponse"]["response"], json!({"error": "boom"}));
    assert_eq!(parts[2]["functionResponse"]["response"], json!({"result": "a", "extra": 1}));

    // An empty text-only systemInstruction is dropped.
    let empty_sys = provider
        .prepare(
            Request {
                model: "gemini-3-flash",
                headers: &HeaderMap::new(),
                body: json!({"systemInstruction": {"parts": [{"text": ""}]}, "contents": [{"role": "user", "parts": [{"text": "hi"}]}]}),
                stream: false,
                operation: Operation::Generate,
                session_id: "s",
                client_session: true,
                native: false,
                listed: &[],
            },
            &credentials,
        )
        .unwrap();
    assert!(empty_sys.body["request"].get("systemInstruction").is_none());
}

#[test]
fn count_tokens_rejects_invalid_200_payloads_and_in_band_errors() {
    let provider = GeminiOAuth::default();
    for bad in
        [json!({}), json!([]), json!({"totalTokens": "17"}), json!({"totalTokens": -1}), json!({"totalTokens": 1.5})]
    {
        let error = provider.output(Operation::CountTokens, bad, "gemini-3-flash", &json!({})).unwrap_err();
        assert_eq!(error.status(), 502, "{error}");
    }
    let in_band = provider
        .output(
            Operation::CountTokens,
            json!({"error": {"code": 503, "message": "overloaded"}}),
            "gemini-3-flash",
            &json!({}),
        )
        .unwrap_err();
    assert_eq!(in_band.status(), 503, "{in_band}");
    assert!(in_band.to_string().contains("overloaded"), "{in_band}");
}

#[test]
fn antigravity_503_honors_retry_hints_and_tos_violation_suspends_on_any_status() {
    let provider = GeminiOAuth::default();
    let structured = json!({"error": {"code": 503, "status": "UNAVAILABLE", "message": "capacity", "details": [
        {"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "23s"}
    ]}});
    let failure = provider.classify(503, &HeaderMap::new(), &structured);
    assert_eq!(failure.scope, proxi::providers::Scope::Model);
    assert_eq!(failure.retry_after, Some(std::time::Duration::from_secs(23)));

    let tos_400 = json!({"error": {"code": 400, "status": "FAILED_PRECONDITION", "message": "violation", "details": [
        {"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "TOS_VIOLATION"}
    ]}});
    let failure = provider.classify(400, &HeaderMap::new(), &tos_400);
    assert_eq!(failure.scope, proxi::providers::Scope::Credentials);
    assert!(failure.retryable);
}

#[test]
fn antigravity_account_refusals_suspend_and_client_or_policy_refusals_end_the_request() {
    let provider = GeminiOAuth::default();
    let info = |reason: &str| json!({"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":reason});
    let scope = |status: u16, body: Value| {
        let failure = provider.classify(status, &HeaderMap::new(), &body);
        (failure.scope, failure.retryable)
    };
    let credentials = (proxi::providers::Scope::Credentials, true);
    for reason in ["ACCOUNT_SUSPENDED", "VALIDATION_REQUIRED", "ineligible_account", "SECURITY_POLICY_VIOLATED"] {
        assert_eq!(scope(403, json!({"error":{"code":403,"details":[info(reason)]}})), credentials, "{reason}");
    }
    // Reasons also come wrapped in a response, in an array, or as an enforcement ID on another reason.
    assert_eq!(scope(403, json!({"response":{"error":{"details":[info("USER_DISABLED")]}}})), credentials);
    assert_eq!(scope(403, json!([{"error":{"details":[info("PROJECT_DISABLED")]}}])), credentials);
    let enforced = json!({"error":{"details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"OTHER",
        "metadata":{"service_suspended_enforcement_id":"e-1"}}]}});
    assert_eq!(scope(403, enforced), credentials);
    // An unsupported client or a required AI policy is refused on every account, so nothing cools down.
    let refused = (proxi::providers::Scope::Model, false);
    assert_eq!(scope(403, json!({"error":{"details":[info("UNSUPPORTED_CLIENT")]}})), refused);
    assert_eq!(scope(403, json!({"error":{"details":[info("AI_POLICY_REQUIRED")]}})), refused);
    // An account refusal outranks a request refusal in the same body, and an untyped detail decides nothing.
    let both = json!({"error":{"details":[info("AI_POLICY_REQUIRED"), info("TOS_VIOLATION")]}});
    assert_eq!(scope(403, both), credentials);
    let untyped = json!({"error":{"details":[{"reason":"ACCOUNT_SUSPENDED"}]}});
    assert_eq!(scope(403, untyped), (proxi::providers::Scope::Account, true));
}

#[test]
fn a_refused_thought_signature_is_retried_with_placeholders() {
    let provider = GeminiOAuth::default();
    let body = json!({"contents":[
        {"role":"user","parts":[{"text":"Hi"}]},
        {"role":"model","parts":[
            {"text":"thinking","thought":true,"thoughtSignature":"sig-a"},
            {"functionCall":{"id":"c1","name":"one","args":{}},"thoughtSignature":"sig-b"},
            {"functionCall":{"id":"c2","name":"two","args":{}}}]},
        {"role":"user","parts":[
            {"functionResponse":{"id":"c1","name":"one","response":{"output":"1"}}},
            {"functionResponse":{"id":"c2","name":"two","response":{"output":"2"}}}]},
        {"role":"model","parts":[{"text":"Done","thoughtSignature":"sig-c"},{"text":"","thoughtSignature":"sig-d"}]},
        {"role":"model","parts":[{"text":"","thoughtSignature":"sig-e"}]},
        {"role":"user","parts":[{"text":"Again"}]}]});
    let error = json!({"error":{"code":400,"message":"Invalid thoughtSignature in model content"}});
    let repaired = provider.repair(400, &error, &body).unwrap();
    assert_eq!(
        repaired["contents"],
        json!([
            {"role":"user","parts":[{"text":"Hi"}]},
            {"role":"model","parts":[
                {"functionCall":{"id":"c1","name":"one","args":{}},"thoughtSignature":"skip_thought_signature_validator"},
                {"functionCall":{"id":"c2","name":"two","args":{}}}]},
            {"role":"user","parts":[
                {"functionResponse":{"id":"c1","name":"one","response":{"output":"1"}}},
                {"functionResponse":{"id":"c2","name":"two","response":{"output":"2"}}}]},
            {"role":"model","parts":[{"text":"Done"}]},
            {"role":"user","parts":[{"text":"Again"}]}])
    );
    // The repair adds no field the request did not have.
    assert_eq!(repaired.as_object().unwrap().len(), 1, "{repaired}");
    // Other refusals, and a body with nothing to remove, are not repaired.
    assert!(provider.repair(400, &json!({"error":{"message":"bad schema"}}), &body).is_none());
    assert!(provider.repair(400, &error, &repaired).is_none());
    let corrupted = json!({"error":{"message":"Corrupted thought signature."}});
    let mismatch = "contents[1].parts[0]: Tool type of function_call part does not match with tool call context.";
    assert!(provider.repair(400, &json!({"error":{"message":mismatch}}), &body).is_some());
    assert!(proxi::providers::GeminiApi::default().repair(400, &corrupted, &body).is_some());
}

#[test]
fn antigravity_guards_null_system_instruction_snake_case_configs_and_split_native_tool_turns() {
    let credentials = Credentials {
        access_token: Secret::new("access"),
        project_id: Some("project".into()),
        ..Credentials::default()
    };
    let provider = GeminiOAuth::default();
    let body = json!({
        "systemInstruction": null,
        "system_instruction": null,
        "generation_config": {
            "max_output_tokens": 4096,
            "response_schema": {"type": 6, "properties": {
                "status": {"type": 1, "enum": ["ok", "", "  ", null]},
                "blank_only": {"enum": ["", null]}
            }},
            "responseJsonSchema": {"type": "object"}
        },
        "tool_config": {"include_server_side_tool_invocations": true},
        "contents": [
            {"role": "assistant", "parts": [{"text": "earlier"}]},
            {"role": "model", "parts": [
                {"function_call": {"id": "c1", "name": "first", "args": {}}},
                {"function_call": {"id": "c2", "name": "second", "args": {}}}
            ]},
            {"role": "user", "parts": [{"function_response": {"id": "c2", "name": "second", "response": {"result": "two"}}}]},
            {"role": "user", "parts": [{"function_response": {"id": "c1", "name": "first", "response": {"result": "one"}}}]}
        ]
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
                client_session: true,
                native: true,
                listed: &[],
            },
            &credentials,
        )
        .unwrap();
    let inner = &prepared.body["request"];
    assert!(inner.get("systemInstruction").is_none());
    assert!(inner.get("system_instruction").is_none());
    assert!(inner.get("tool_config").is_none());
    // A snake_case config moves under its camelCase name; the schema keeps the spelling it came with.
    assert!(inner.get("generation_config").is_none());
    assert!(inner["generationConfig"].get("max_output_tokens").is_none());
    assert!(inner["generationConfig"].get("responseSchema").is_none());
    assert!(inner["generationConfig"].get("responseJsonSchema").is_none());

    let schema = &inner["generationConfig"]["response_schema"];
    assert_eq!(schema["type"], "object");
    let status = &schema["properties"]["status"];
    assert_eq!(status["type"], "string");
    assert_eq!(status["enum"], json!(["ok"]));
    assert_eq!(status["nullable"], true);
    assert!(status["description"].as_str().unwrap().contains("Empty string \"\" allowed"));
    let blank_only = &schema["properties"]["blank_only"];
    assert!(blank_only.get("enum").is_none());
    assert_eq!(blank_only["type"], "string");
    assert_eq!(blank_only["nullable"], true);

    let contents = inner["contents"].as_array().unwrap();
    // Leading assistant turn gets a leading empty user turn, and split function_response turns merge in call order.
    assert_eq!(contents[0], json!({"role": "user", "parts": [{"text": ""}]}));
    assert_eq!(contents[1]["role"], "assistant");
    assert_eq!(contents[2]["role"], "model");
    assert_eq!(contents.len(), 4, "{contents:?}");
    let merged = contents[3]["parts"].as_array().unwrap();
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0]["function_response"]["id"], "c1");
    assert_eq!(merged[0]["function_response"]["response"], json!({"output": "one"}));
    assert_eq!(merged[1]["function_response"]["id"], "c2");
    assert_eq!(merged[1]["function_response"]["response"], json!({"output": "two"}));
}

/// The request Antigravity receives for `body`, sent as a generation or a token count with a model the catalog has
/// not described.
fn prepared(body: Value, operation: Operation, credentials: &Credentials) -> Value {
    GeminiOAuth::default()
        .prepare(
            Request {
                model: "gemini-prepare-test",
                headers: &HeaderMap::new(),
                body,
                stream: false,
                operation,
                session_id: "s",
                client_session: false,
                native: true,
                listed: &[],
            },
            credentials,
        )
        .unwrap()
        .body
}

fn project_credentials() -> Credentials {
    Credentials {
        access_token: Secret::new("access"),
        project_id: Some("project".into()),
        account_id: Some("a@example.test".into()),
        ..Credentials::default()
    }
}

#[test]
fn thinking_aliases_merge_and_normalize_for_generation_and_token_counts() {
    // A blank camelCase level must not hide the snake_case one, nor drop its flags. Reference: CLIProxyAPI 0d88003c,
    // 69a29897, and 42436825.
    let credentials = project_credentials();
    let body = json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],
        "generationConfig":{"temperature":0.5,"thinkingConfig":{"thinkingLevel":"  ","includeThoughts":null}},
        "generation_config":{"temperature":0.1,"thinking_config":{"thinking_level":"high","include_thoughts":true}}});
    for operation in [Operation::Generate, Operation::CountTokens] {
        let request = prepared(body.clone(), operation, &credentials)["request"].clone();
        assert!(request.get("generation_config").is_none(), "{request}");
        assert_eq!(request["generationConfig"]["temperature"], 0.5, "{request}");
        assert_eq!(
            request["generationConfig"]["thinkingConfig"],
            json!({"thinkingLevel":"HIGH","includeThoughts":true}),
            "{operation:?}"
        );
    }
}

#[test]
fn a_numeric_or_mixed_alias_none_tool_mode_keeps_search_off() {
    // Reference: CLIProxyAPI 42436825, antigravityToolChoiceModeIsNoneDoc.
    let credentials = project_credentials();
    let search = |config: Value| {
        let mut body = json!({"contents":[{"role":"user","parts":[{"text":"news"}]}],"tools":[{"googleSearch":{}}]});
        if !config.is_null() {
            body.as_object_mut().unwrap().extend(config.as_object().unwrap().clone());
        }
        prepared(body, Operation::Generate, &credentials)
    };
    assert_eq!(search(Value::Null)["requestType"], "web_search");
    for config in [
        json!({"tool_config":{"function_calling_config":{"mode":3}}}),
        json!({"toolConfig":{"function_calling_config":{"mode":" none "}}}),
        json!({"tool_config":{"functionCallingConfig":{"mode":"3"}}}),
    ] {
        let body = search(config.clone());
        assert_eq!(body["requestType"], "agent", "{config}");
        assert!(body["request"].get("tools").is_none(), "{config}");
        let request = &body["request"];
        let mode = ["toolConfig", "tool_config"]
            .iter()
            .flat_map(|key| {
                ["functionCallingConfig", "function_calling_config"].map(|inner| &request[key][inner]["mode"])
            })
            .find(|mode| !mode.is_null())
            .unwrap();
        assert_eq!(mode, "NONE", "{config}");
    }
}

#[test]
fn content_session_ids_read_roleless_turns_as_the_users_and_skip_thoughts() {
    // Reference: CLIProxyAPI 957ac8f3 and 6c779d14.
    let credentials = project_credentials();
    let session = |contents: Value| {
        prepared(json!({"contents":contents}), Operation::Generate, &credentials)["request"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let plain = session(json!([{"role":"user","parts":[{"text":"first question"}]}]));
    assert_eq!(plain, session(json!([{"parts":[{"text":"first question"}]}])));
    assert_eq!(plain, session(json!([{"role":null,"parts":[{"text":"first question"}]}])));
    assert_eq!(plain, session(json!([{"role":"User","parts":[{"text":"first question"}]}])));
    assert_eq!(
        plain,
        session(json!([{"role":"user","parts":[{"text":"a thought","thought":true},{"text":"first question"}]}]))
    );
}

#[test]
fn a_refused_signature_is_scrubbed_from_nested_carriers_too() {
    // Reference: CLIProxyAPI 99eb4a3b, scrubAntigravityPartDoc.
    let provider = GeminiOAuth::default();
    let body = json!({
        "systemInstruction":{"parts":[{"text":"rules","extraContent":{"google":{"thought_signature":"sig-s"}}}]},
        "contents":[
            {"role":"user","parts":[{"text":"Hi"}]},
            {"role":"model","parts":[{"functionCall":{"id":"c1","name":"one","args":{},"thoughtSignature":"sig-a"}}]},
            {"role":"user","parts":[{"functionResponse":{"id":"c1","name":"one","response":{"output":"1"},
                "thought_signature":"sig-b",
                "parts":[{"inlineData":{"mimeType":"image/png","data":"AA=="},"thoughtSignature":"sig-c",
                    "functionResponse":{"name":"inner","parts":[{"text":"deep","thoughtSignature":"sig-d"}]}}]}}]}]});
    let error = json!({"error":{"code":400,"message":"Invalid thought_signature"}});
    let repaired = provider.repair(400, &error, &body).unwrap();
    let text = repaired.to_string();
    for signature in ["sig-a", "sig-b", "sig-c", "sig-d", "sig-s"] {
        assert!(!text.contains(signature), "{signature}: {text}");
    }
    // The call keeps the placeholder Gemini accepts, and the tool result keeps its media.
    assert_eq!(repaired["contents"][1]["parts"][0]["thoughtSignature"], "skip_thought_signature_validator");
    assert_eq!(repaired["contents"][2]["parts"][0]["functionResponse"]["parts"][0]["inlineData"]["data"], "AA==");
}

#[test]
fn quota_waits_read_resets_in_and_localized_messages_and_capacity_cools_the_model() {
    // Reference: CLIProxyAPI 60be7d9e and a9eeb938.
    use std::time::Duration;
    let provider = GeminiOAuth::default();
    let mut header = HeaderMap::new();
    header.insert("retry-after", "30".parse().unwrap());
    let resets = json!({"error":{"code":429,"message":"Quota exhausted. Resets in 2h30m."}});
    let localized = json!({"error":{"code":429,"message":"exhausted","details":[
        {"@type":"type.googleapis.com/google.rpc.LocalizedMessage","locale":"en-US","message":"You can retry in 45s."}]}});
    // Antigravity's own hints come before the header.
    assert_eq!(provider.classify(429, &header, &resets).retry_after, Some(Duration::from_secs(9000)));
    assert_eq!(provider.classify(429, &header, &localized).retry_after, Some(Duration::from_secs(45)));
    // The public API keeps the header first.
    let api = proxi::providers::GeminiApi::default();
    assert_eq!(api.classify(429, &header, &localized).retry_after, Some(Duration::from_secs(30)));
    assert_eq!(api.classify(429, &HeaderMap::new(), &localized).retry_after, Some(Duration::from_secs(45)));

    let capacity = json!({"code":429,"message":"no capacity","details":[{"reason":"MODEL_CAPACITY_EXHAUSTED"}]});
    assert_eq!(provider.classify(429, &HeaderMap::new(), &capacity).scope, proxi::providers::Scope::Model);
}

#[tokio::test]
async fn project_lookup_errors_keep_their_wait_and_account_refusals() {
    // Reference: CLIProxyAPI 64e7647d, missingAntigravityProjectIDError.
    for (status, body) in [
        (
            429,
            json!({"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"slow down","details":[
                {"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"120s"}]}}),
        ),
        (
            403,
            json!({"error":{"code":403,"message":"suspended","details":[
                {"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"TOS_VIOLATION",
                 "metadata":{"appeal_url":"https://support.google.com/appeal?plt=secret-token"}}]}}),
        ),
    ] {
        let onboarded = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/v1internal:loadCodeAssist",
                post(move || async move { (axum::http::StatusCode::from_u16(status).unwrap(), Json(body.clone())) }),
            )
            .route(
                "/v1internal:onboardUser",
                post({
                    let onboarded = onboarded.clone();
                    move || {
                        onboarded.fetch_add(1, Ordering::SeqCst);
                        async { Json(json!({"done":true})) }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let provider = GeminiOAuth::with_endpoints(&url, format!("{url}/token"), format!("{url}/userinfo"));
        let credentials = Credentials {
            access_token: Secret::new("access"),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            email: Some("a@example.test".into()),
            ..Credentials::default()
        };
        let client = proxi::transport::client(provider.http_profile()).unwrap();
        let error = provider.refresh(&client, &credentials, false).await.unwrap_err();
        task.abort();
        assert_eq!(onboarded.load(Ordering::SeqCst), 0);
        if status == 429 {
            assert_eq!(error.status(), 429, "{error}");
            assert_eq!(error.retry_after(), Some(std::time::Duration::from_secs(120)), "{error}");
        } else {
            assert!(matches!(error, proxi::Error::Authentication(_)), "{error}");
            assert!(error.to_string().contains("TOS_VIOLATION"), "{error}");
            assert!(!error.to_string().contains("secret-token"), "{error}");
        }
    }
}
