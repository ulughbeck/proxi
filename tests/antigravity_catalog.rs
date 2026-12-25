//! An Antigravity account serves exactly its catalog: the models its plan leaves out go to other accounts, and a
//! thinking group's levels go to the group's members.

mod common;

use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use common::{call, serve, split};
use proxi::auth::{Credentials, Store};
use proxi::providers::{GeminiApi, GeminiOAuth, Registry};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};

/// The requests each upstream received: `(account, model, thinking level)`.
type Seen = Arc<Mutex<Vec<(&'static str, String, Value)>>>;

fn sse(value: Value) -> Response {
    split(format!("data: {value}\n\n"))
}

fn answer() -> Value {
    json!({"candidates":[{"content":{"role":"model","parts":[{"text":"hello"}]},"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":1}})
}

/// A free Antigravity plan, as Google lists it: Gemini 4 is marked disabled, and Gemini 3.8 Flash is a group whose
/// levels are separate models.
fn catalog() -> Value {
    json!({
        "models": {
            "gemini-4-neon-disabled": {"displayName":"Gemini 4 Neon","disabled":true},
            "gemini-4-internal": {"displayName":"Gemini 4 Internal","isInternal":true},
            "gemini-4-unpublished": {"displayName":"Gemini 4 Unpublished","visibility":"PRIVATE"},
            "gemini-4-withheld": {"displayName":"Gemini 4 Withheld","available":false},
            "gemini-3.5-flash-lite": {"displayName":"Gemini 3.5 Flash Lite"},
            "gemini-3.8-flash-low": {"displayName":"Gemini 3.8 Flash (Low)"},
            "gemini-3.8-flash-medium": {"displayName":"Gemini 3.8 Flash (Medium)"},
            "gemini-3.8-flash-high": {"displayName":"Gemini 3.8 Flash (High)"},
            "gemini-3.8-flash-tiered": {}
        },
        "groupedModels": {
            "gemini-3.8-flash": {"displayName":"Gemini 3.8 Flash","supportedThinkingLevels":[
                {"thinkingSuffix":"low"},{"thinkingSuffix":"medium"},{"thinkingSuffix":"high"}]}
        }
    })
}

async fn fixture() -> (Arc<Gateway>, common::Server, tempfile::TempDir, Seen) {
    let seen: Seen = Default::default();
    let upstream = serve(
        Router::new()
            .route("/v1internal:fetchAvailableModels", post(|| async { Json(catalog()) }))
            .route(
                "/v1internal:streamGenerateContent",
                post(|State(seen): State<Seen>, Json(body): Json<Value>| async move {
                    let level = body["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"].clone();
                    seen.lock().unwrap().push(("subscription", body["model"].as_str().unwrap().into(), level));
                    sse(json!({"response":answer()}))
                }),
            )
            .route(
                "/v1beta/models",
                get(|| async {
                    let models = ["gemini-4-neon", "gemini-3.8-flash"].map(
                        |id| json!({"name":format!("models/{id}"),"supportedGenerationMethods":["generateContent"]}),
                    );
                    Json(json!({"models":models}))
                }),
            )
            .route(
                "/v1beta/models/{action}",
                post(|State(seen): State<Seen>, Path(action): Path<String>, Json(body): Json<Value>| async move {
                    let model = action.split(':').next().unwrap().to_string();
                    seen.lock().unwrap().push((
                        "api key",
                        model,
                        body["generationConfig"]["thinkingConfig"]["thinkingLevel"].clone(),
                    ));
                    sse(answer())
                }),
            )
            .with_state(seen.clone()),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    let subscription = Credentials {
        access_token: proxi::auth::Secret::new("google-token"),
        project_id: Some("aicode-consumers".into()),
        email: Some("free@example.invalid".into()),
        ..Credentials::default()
    };
    store.insert("gemini-oauth", subscription, Some("free-plan")).unwrap();
    store.insert("gemini-api", Credentials::api_key("paid-key").unwrap(), Some("paid-key")).unwrap();
    let mut registry = Registry::default();
    registry
        .register(Arc::new(GeminiOAuth::with_endpoints(
            &upstream.url,
            format!("{}/unused-token", upstream.url),
            format!("{}/unused-userinfo", upstream.url),
        )))
        .unwrap();
    registry.register(Arc::new(GeminiApi::with_endpoint(format!("{}/v1beta", upstream.url)))).unwrap();
    let gateway = Gateway::load(registry, store, Settings::default()).unwrap();
    assert!(gateway.refresh_models().await.is_empty());
    (gateway, upstream, dir, seen)
}

/// The upstream request a client request led to. The mock records each request before it answers.
fn last(seen: &Seen) -> (&'static str, String, Value) {
    seen.lock().unwrap().last().cloned().unwrap()
}

async fn generate(gateway: &Arc<Gateway>, seen: &Seen, model: &str, thinking: Value) -> (&'static str, String, Value) {
    let mut body = json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]});
    if !thinking.is_null() {
        body["generationConfig"] = json!({"thinkingConfig":thinking});
    }
    let (status, _, text) = call(gateway, &format!("/v1beta/models/{model}:streamGenerateContent"), body).await;
    assert!(status.is_success(), "{model}: {text}");
    assert!(text.contains("hello"), "{model}: {text}");
    last(seen)
}

#[tokio::test]
async fn a_model_the_plan_leaves_out_goes_straight_to_another_account() {
    let (gateway, _server, _dir, seen) = fixture().await;
    let list = common::get_json(&gateway, "/v1/models").await;
    let ids = list["data"].as_array().unwrap().iter().map(|model| model["id"].as_str().unwrap()).collect::<Vec<_>>();
    assert!(!ids.contains(&"gemini-4-neon-disabled"), "{ids:?}");
    for hidden in ["gemini-4-internal", "gemini-4-unpublished", "gemini-4-withheld"] {
        assert!(!ids.contains(&hidden), "{ids:?}");
    }
    let (account, model, _) = generate(&gateway, &seen, "gemini-4-neon", Value::Null).await;
    assert_eq!((account, model.as_str()), ("api key", "gemini-4-neon"));
    // The subscription was never asked for the model it does not have.
    assert!(seen.lock().unwrap().iter().all(|(account, _, _)| *account != "subscription"));
}

#[tokio::test]
async fn a_thinking_group_level_reaches_the_member_that_serves_it() {
    let (gateway, _server, _dir, seen) = fixture().await;
    let list = common::get_json(&gateway, "/v1/models").await;
    let group = list["data"].as_array().unwrap().iter().find(|model| model["id"] == "gemini-3.8-flash").unwrap();
    assert_eq!(group["thinking"]["levels"], json!(["low", "medium", "high"]));
    for (thinking, member, level) in [
        (json!({"thinkingLevel":"LOW"}), "gemini-3.8-flash-low", "LOW"),
        (json!({"thinkingLevel":"medium","includeThoughts":true}), "gemini-3.8-flash-medium", "MEDIUM"),
        // The plan has no `xhigh` member, so the nearest level serves it.
        (json!({"thinkingLevel":"XHIGH"}), "gemini-3.8-flash-high", "HIGH"),
        (json!({"thinkingBudget":1024}), "gemini-3.8-flash-low", "LOW"),
        // Without a level, Gemini's own default.
        (Value::Null, "gemini-3.8-flash-high", "HIGH"),
    ] {
        let (account, model, sent) = generate(&gateway, &seen, "gemini-3.8-flash", thinking.clone()).await;
        assert_eq!((account, model.as_str(), sent.as_str()), ("subscription", member, Some(level)), "{thinking}");
    }
    // A translated client reaches the same member through its own reasoning field.
    let body =
        json!({"model":"gemini-3.8-flash","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"medium"});
    let (status, _, text) = call(&gateway, "/v1/chat/completions", body).await;
    assert!(status.is_success(), "{text}");
    let (account, model, _) = last(&seen);
    assert_eq!((account, model.as_str()), ("subscription", "gemini-3.8-flash-medium"));
}

#[tokio::test]
async fn dedicated_search_goes_only_to_models_the_catalog_names_for_it() {
    // Reference: CLIProxyAPI a5f818fb, where thinking variants inherit their group's search support and a variant's
    // own lack of it stands.
    // What a catalog says of a model is shared by the whole process, so these families are this test's own.
    type Sent = Arc<Mutex<Vec<(String, Value)>>>;
    let seen: Sent = Default::default();
    let catalog = json!({
        "models": {
            "gemini-3.5-flash-lite": {},
            "gemini-search-yes": {},
            "gemini-3.7-flash-low": {}, "gemini-3.7-flash-high": {},
            "gemini-3.9-pro-low": {}, "gemini-3.9-pro-high": {}
        },
        "groupedModels": {
            "gemini-3.7-flash": {"supportedThinkingLevels":[{"thinkingSuffix":"low"},{"thinkingSuffix":"high"}]},
            "gemini-3.9-pro": {"supportedThinkingLevels":[{"thinkingSuffix":"low"},{"thinkingSuffix":"high"}]}
        },
        "webSearchModelIds": ["gemini-search-yes", "gemini-3.7-flash", "gemini-3.9-pro-high"]
    });
    let upstream = serve(
        Router::new()
            .route("/v1internal:fetchAvailableModels", post(move || async move { Json(catalog.clone()) }))
            .route(
                "/v1internal:streamGenerateContent",
                post(|State(seen): State<Sent>, Json(body): Json<Value>| async move {
                    seen.lock().unwrap().push((body["model"].as_str().unwrap().into(), body.clone()));
                    sse(json!({"response":answer()}))
                }),
            )
            .with_state(seen.clone()),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    let subscription = Credentials {
        access_token: proxi::auth::Secret::new("google-token"),
        project_id: Some("project".into()),
        email: Some("search@example.invalid".into()),
        ..Credentials::default()
    };
    store.insert("gemini-oauth", subscription, Some("subscription")).unwrap();
    let mut registry = Registry::default();
    registry
        .register(Arc::new(GeminiOAuth::with_endpoints(
            &upstream.url,
            format!("{}/unused-token", upstream.url),
            format!("{}/unused-userinfo", upstream.url),
        )))
        .unwrap();
    let gateway = Gateway::load(registry, store, Settings::default()).unwrap();
    assert!(gateway.refresh_models().await.is_empty());

    for (model, level, member, dedicated) in [
        ("gemini-search-yes", None, "gemini-search-yes", true),
        ("gemini-3.5-flash-lite", None, "gemini-3.5-flash-lite", false),
        ("gemini-3.7-flash", Some("LOW"), "gemini-3.7-flash-low", true),
        ("gemini-3.9-pro", Some("HIGH"), "gemini-3.9-pro-high", true),
        ("gemini-3.9-pro", Some("LOW"), "gemini-3.9-pro-low", false),
    ] {
        let mut body =
            json!({"contents":[{"role":"user","parts":[{"text":"news today"}]}],"tools":[{"googleSearch":{}}]});
        if let Some(level) = level {
            body["generationConfig"] = json!({"thinkingConfig":{"thinkingLevel":level}});
        }
        let (status, _, text) = call(&gateway, &format!("/v1beta/models/{model}:streamGenerateContent"), body).await;
        assert!(status.is_success(), "{model}: {text}");
        let (sent, request) = seen.lock().unwrap().last().cloned().unwrap();
        assert_eq!(sent, member);
        let label = format!("{member}: {request}");
        if dedicated {
            assert_eq!(request["requestType"], "web_search", "{label}");
            assert!(request["request"]["tools"][0]["googleSearch"].is_object(), "{label}");
        } else {
            assert_eq!(request["requestType"], "agent", "{label}");
            assert!(request["request"].get("tools").is_none(), "{label}");
        }
    }
}

#[tokio::test]
async fn a_bare_gemini_family_reaches_the_variant_for_its_level() {
    // Reference: CLIProxyAPI 99df9c6d, which lists a family the catalog only names by its suffixed variants and
    // resolves it by the requested level or its default variant order.
    type Sent = Arc<Mutex<Vec<(String, Value)>>>;
    let seen: Sent = Default::default();
    let catalog = json!({
        "models": {
            "gemini-4-direct": {}, "gemini-4-direct-high": {},
            "gemini-4-neon-low": {"displayName":"Gemini 4 Neon (Low)"},
            "gemini-4-neon-medium": {"displayName":"Gemini 4 Neon (Medium)"},
            "gemini-4-neon-high": {"displayName":"Gemini 4 Neon (High)"},
            "gemini-4-neon-xhigh": {"displayName":"Gemini 4 Neon (XHigh)"},
            "gemini-3.9-flash-tiered": {"displayName":"Gemini 3.9 Flash (Tiered)"},
            "gemini-4-ultra-high": {"displayName":"Gemini 4 Ultra (High)","disabled":true},
            "gemini-3.7-pro": {"displayName":"Gemini 3.7 Pro","disabled":true},
            "gemini-3.7-pro-high": {},
            "gemini-3.8-grouped-high": {}, "gemini-3.8-grouped-tiered": {}, "gemini-3.8-grouped-low": {}
        },
        "groupedModels": {
            "gemini-3.8-grouped": {"supportedThinkingLevels":[{"thinkingSuffix":"high"}]}
        },
        "webSearchModelIds": ["gemini-4-neon-high"]
    });
    let upstream = serve(
        Router::new()
            .route("/v1internal:fetchAvailableModels", post(move || async move { Json(catalog.clone()) }))
            .route(
                "/v1internal:streamGenerateContent",
                post(|State(seen): State<Sent>, Json(body): Json<Value>| async move {
                    seen.lock().unwrap().push((body["model"].as_str().unwrap().into(), body.clone()));
                    sse(json!({"response":answer()}))
                }),
            )
            .with_state(seen.clone()),
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    let subscription = Credentials {
        access_token: proxi::auth::Secret::new("google-token"),
        project_id: Some("project".into()),
        email: Some("family@example.invalid".into()),
        ..Credentials::default()
    };
    store.insert("gemini-oauth", subscription, Some("subscription")).unwrap();
    let mut registry = Registry::default();
    registry
        .register(Arc::new(GeminiOAuth::with_endpoints(
            &upstream.url,
            format!("{}/unused-token", upstream.url),
            format!("{}/unused-userinfo", upstream.url),
        )))
        .unwrap();
    let gateway = Gateway::load(registry, store, Settings::default()).unwrap();
    assert!(gateway.refresh_models().await.is_empty());

    let list = common::get_json(&gateway, "/v1/models").await;
    let entry = |id: &str| list["data"].as_array().unwrap().iter().find(|model| model["id"] == id).cloned();
    let neon = entry("gemini-4-neon").expect("the level family is listed");
    assert_eq!(neon["thinking"]["levels"], json!(["low", "medium", "high", "xhigh"]));
    assert_eq!(neon["display_name"], "Gemini 4 Neon");
    assert_eq!(neon["web_search"], true);
    assert_eq!(entry("gemini-3.9-flash").expect("the tiered family is listed")["display_name"], "Gemini 3.9 Flash");
    // A family whose only variant the plan withholds, one the catalog withholds by name, and a declared group's
    // undeclared member add nothing.
    assert!(entry("gemini-4-ultra").is_none());
    assert!(entry("gemini-3.7-pro").is_none());
    assert_eq!(entry("gemini-3.8-grouped").unwrap()["thinking"]["levels"], json!(["high"]));

    let send = |model: &'static str, level: Option<&'static str>, search: bool| {
        let gateway = gateway.clone();
        let seen = seen.clone();
        async move {
            let mut body = json!({"contents":[{"role":"user","parts":[{"text":"news today"}]}]});
            if search {
                body["tools"] = json!([{"googleSearch":{}}]);
            }
            if let Some(level) = level {
                body["generationConfig"] = json!({"thinkingConfig":{"thinkingLevel":level}});
            }
            let (status, _, text) =
                call(&gateway, &format!("/v1beta/models/{model}:streamGenerateContent"), body).await;
            assert!(status.is_success(), "{model}: {text}");
            seen.lock().unwrap().last().cloned().unwrap()
        }
    };
    for (level, member, sent) in [
        (None, "gemini-4-neon-high", "HIGH"),
        (Some("low"), "gemini-4-neon-low", "LOW"),
        (Some("XHIGH"), "gemini-4-neon-xhigh", "XHIGH"),
        (Some("MAX"), "gemini-4-neon-high", "HIGH"),
    ] {
        let (model, request) = send("gemini-4-neon", level, false).await;
        assert_eq!(model, member, "{level:?}");
        assert_eq!(request["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"], sent, "{level:?}");
    }
    assert_eq!(send("gemini-4-direct", Some("HIGH"), false).await.0, "gemini-4-direct");
    assert_eq!(send("gemini-3.8-grouped", Some("LOW"), false).await.0, "gemini-3.8-grouped-high");
    let (model, request) = send("gemini-3.9-flash", Some("medium"), false).await;
    assert_eq!(model, "gemini-3.9-flash-tiered");
    assert_eq!(request["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"], "MEDIUM");
    // Dedicated search follows the variant a level resolves to.
    let (model, request) = send("gemini-4-neon", None, true).await;
    assert_eq!((model.as_str(), &request["requestType"]), ("gemini-4-neon-high", &json!("web_search")));
    let (model, request) = send("gemini-4-neon", Some("LOW"), true).await;
    assert_eq!((model.as_str(), &request["requestType"]), ("gemini-4-neon-low", &json!("agent")));
}
