//! The model list each client sees, built from what each account's upstream lists, and the account checks that
//! read those lists.

mod common;

use axum::extract::RawQuery;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use common::{
    Server, call, chatgpt, claude_profile, credentials, gateway, get_json, registry, reply, start_with, status,
};
use proxi::auth::{Credentials, Store};
use proxi::providers::{AnthropicApi, AnthropicOAuth, OpenAiApi, Provider};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};

/// Model lists for both vendors. ChatGPT refuses a public API model on a subscription.
async fn upstream() -> Server {
    let models = Router::new()
        .route(
            "/models",
            get(|| async {
                // The public API's `data` list, and the Codex backend's `models` list.
                Json(json!({"object":"list","data":[
                    {"id":"gpt-4.1-mini","object":"model","created":1,"owned_by":"system"},
                    {"id":"gpt-5.5","object":"model","created":2,"owned_by":"system"},
                    {"id":"text-embedding-3-small","object":"model","created":3,"owned_by":"system"}
                ],"models":[
                    {"slug":"gpt-5.4","display_name":"GPT-5.4","priority":1,"upstream_marker":true,"context_window":272000,
                     "supported_in_api":false,"visibility":"list",
                     "supported_reasoning_levels":[{"effort":"low"},{"effort":"medium"},{"effort":"high"},{"effort":"xhigh"}]},
                    {"slug":"gpt-7-preview","display_name":"GPT-7 Preview","priority":2}
                ]}))
            }),
        )
        .route(
            "/v1/models",
            get(|headers: HeaderMap, RawQuery(query): RawQuery| async move {
                // An API key, or a subscription token with the OAuth beta on the beta endpoint, as Claude Code sends.
                let subscription = headers.contains_key("authorization")
                    && headers.get("anthropic-beta").is_some_and(|beta| beta.to_str().unwrap().contains("oauth-2025-04-20"))
                    && query.is_some_and(|query| query.contains("beta=true"));
                if !headers.contains_key("x-api-key") && !subscription {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                let supported = json!({"supported": true});
                let unsupported = json!({"supported": false});
                Json(json!({"data":[
                    {"id":"claude-sonnet-4-6","type":"model","display_name":"Claude Sonnet 4.6","created_at":"2026-02-17T00:00:00Z",
                     "max_input_tokens":200000,"max_tokens":64000,"capabilities":{
                        "thinking":{"supported":true,"types":{"adaptive":supported,"enabled":supported,"disabled":supported}},
                        "effort":{"supported":true,"low":supported,"medium":supported,"high":supported,"xhigh":unsupported,"max":supported}}},
                    {"id":"claude-preview-9","type":"model","display_name":"Claude Preview 9","created_at":"2026-09-01T00:00:00Z"}
                ],"has_more":false,"first_id":"claude-sonnet-4-6","last_id":"claude-preview-9"}))
                .into_response()
            }),
        )
        .merge(claude_profile());
    let subscription = reply(|_, body| {
        if body["model"] == "gpt-4.1-mini" {
            let detail = "The 'gpt-4.1-mini' model is not supported when using Codex with a ChatGPT account.";
            return status(400, json!({"detail": detail}));
        }
        common::responses_hello(&body)
    });
    start_with(vec![("ready", subscription), ("sk-key", chatgpt())], models).await
}

#[tokio::test]
async fn model_lists_use_client_shapes_and_include_metadata() {
    let upstream = upstream().await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    assert!(gateway.refresh_models().await.is_empty());
    let value = get_json(&gateway, "/v1/models").await;
    assert!(!value["data"].as_array().unwrap().is_empty());
    let value = get_json(&gateway, "/v1/models?client_version=0.154.0").await;
    assert!(!value["models"].as_array().unwrap().is_empty());
    let value = get_json(&gateway, "/v1/models/gpt-5.4").await;
    assert_eq!(value["context_length"], 272000);
    assert_eq!(value["thinking"]["levels"], json!(["low", "medium", "high", "xhigh"]));
}

#[tokio::test]
async fn api_key_model_lists_drive_routing_and_the_model_list() {
    let upstream = upstream().await;
    let accounts = [("openai-api", "sk-key"), ("openai-oauth", "ready"), ("anthropic-api", "sk-ant-api-key")];
    let (gateway, _dir) = gateway(&upstream, &accounts, "");
    assert!(gateway.refresh_models().await.is_empty());
    let models = get_json(&gateway, "/v1/models").await;
    let ids = models["data"].as_array().unwrap().iter().filter_map(|m| m["id"].as_str()).collect::<Vec<_>>();
    for id in ["gpt-4.1-mini", "claude-preview-9", "claude-sonnet-4-6", "gpt-5.4", "gpt-7-preview"] {
        assert!(ids.contains(&id), "{id} missing from {ids:?}");
    }
    assert!(!ids.contains(&"text-embedding-3-small"));
    // Anthropic's capabilities describe the model's reasoning.
    let sonnet = models["data"].as_array().unwrap().iter().find(|m| m["id"] == "claude-sonnet-4-6").unwrap();
    assert_eq!(sonnet["thinking"]["levels"], json!(["low", "medium", "high", "max"]));
    assert_eq!(sonnet["thinking"]["dynamic_allowed"], true);
    assert_eq!(sonnet["context_length"], 200000);
    assert!(models["data"].as_array().unwrap().iter().all(|model| model.get("client").is_none()));
    // Codex receives the ChatGPT backend's own entries, and entries built from other models' metadata.
    let codex = get_json(&gateway, "/v1/models?client_version=1").await;
    let entry = |slug: &str| codex["models"].as_array().unwrap().iter().find(|model| model["slug"] == slug).cloned();
    assert_eq!(entry("gpt-5.4").unwrap()["upstream_marker"], true);
    assert_eq!(entry("gpt-7-preview").unwrap()["display_name"], "GPT-7 Preview");
    let claude = entry("claude-sonnet-4-6").unwrap();
    assert_eq!(claude["context_window"], 200000);
    // Built on the ChatGPT entry, so Codex finds every key it requires, with Codex-only features off.
    assert_eq!(claude["tool_mode"], "direct");
    assert_eq!(claude["visibility"], "list");
    assert_eq!(claude["supported_in_api"], true);
    assert_eq!(claude["use_responses_lite"], false);
    assert_eq!(claude["supports_image_detail_original"], false);
    assert!(claude["base_instructions"].as_str().unwrap().starts_with("You are Codex"));
    assert_eq!(claude["priority"], 1);
    assert_eq!(claude["supported_reasoning_levels"].as_array().unwrap().len(), 4);

    // ChatGPT rejects a public API model, so the API key that lists it answers instead.
    let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-4.1-mini","input":"question"})).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    // A model missing from the key's list has no account.
    let (status, _, _) = call(
        &gateway,
        "/v1/messages",
        json!({"model":"claude-opus-5-5","max_tokens":16,"messages":[{"role":"user","content":"question"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(upstream.calls(), ["ready", "sk-key"]);
}

#[tokio::test]
async fn subscription_model_lists_are_cached_between_runs_and_follow_the_accounts() {
    let upstream = upstream().await;
    let auth = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let cache = home.path().join("models.json");
    let store = Store::new(auth.path());
    store.insert("openai-oauth", credentials("ready"), Some("chatgpt")).unwrap();
    store.insert("anthropic-oauth", credentials("ready"), Some("claude")).unwrap();
    let load = || {
        let settings = Settings { models: Some(cache.clone()), ..Settings::default() };
        Gateway::load(registry(&upstream.url), store.clone(), settings).unwrap()
    };
    let hour = std::time::Duration::from_secs(3600);
    let gateway = load();
    assert!(gateway.refresh_stale_models(hour).await.is_empty());
    let file: Value = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
    assert_eq!(file["accounts"]["chatgpt"]["provider"], "openai-oauth");
    assert_eq!(file["accounts"]["claude"]["ids"], json!(["claude-preview-9", "claude-sonnet-4-6"]));
    // Each model is stored once, with what its upstream said about it.
    assert_eq!(file["models"]["claude-sonnet-4-6"]["thinking"]["levels"], json!(["low", "medium", "high", "max"]));
    assert_eq!(file["models"]["gpt-5.4"]["client"]["upstream_marker"], true);

    // A new run serves the cached lists without reading them again.
    let gateway = load();
    let before = std::fs::metadata(&cache).unwrap().modified().unwrap();
    assert!(gateway.refresh_stale_models(hour).await.is_empty());
    assert_eq!(std::fs::metadata(&cache).unwrap().modified().unwrap(), before);
    let models = get_json(&gateway, "/v1/models").await;
    let ids = models["data"].as_array().unwrap().iter().filter_map(|m| m["id"].as_str()).collect::<Vec<_>>();
    assert_eq!(ids, ["claude-preview-9", "claude-sonnet-4-6", "gpt-5.4", "gpt-7-preview"]);

    // A removed account's list leaves the cache, with the models only it listed.
    store.remove("claude").unwrap();
    gateway.reload().await.unwrap();
    let file: Value = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
    assert!(file["accounts"]["claude"].is_null());
    assert!(file["models"]["claude-sonnet-4-6"].is_null());
    assert!(!file["models"]["gpt-5.4"].is_null());
}

#[tokio::test]
async fn a_list_read_under_another_client_version_is_read_again() {
    // ChatGPT lists a model only to Codex versions new enough for it, so a new proxi build reads its lists again.
    let models = Router::new().route(
        "/models",
        get(|RawQuery(query): RawQuery| async move {
            let version = format!("client_version={}", proxi::providers::CODEX_VERSION);
            let mut models = vec![json!({"slug":"gpt-6-astra","display_name":"GPT-6 Astra"})];
            if query.is_some_and(|query| query.contains(&version)) {
                models.push(json!({"slug":"gpt-6.2-astra","display_name":"GPT-6.2 Astra"}));
            }
            Json(json!({ "models": models }))
        }),
    );
    let upstream = start_with(vec![], models).await;
    let auth = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let cache = home.path().join("models.json");
    let store = Store::new(auth.path());
    store.insert("openai-oauth", credentials("ready"), Some("chatgpt")).unwrap();
    let load = || {
        let settings = Settings { models: Some(cache.clone()), ..Settings::default() };
        Gateway::load(registry(&upstream.url), store.clone(), settings).unwrap()
    };
    let ids = |gateway: &std::sync::Arc<Gateway>| {
        let gateway = gateway.clone();
        async move {
            let models = get_json(&gateway, "/v1/models").await;
            models["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect::<Vec<_>>()
        }
    };
    let hour = std::time::Duration::from_secs(3600);

    // A list cached by an older build, which presented as an older Codex version.
    let gateway = load();
    assert!(gateway.refresh_stale_models(hour).await.is_empty());
    drop(gateway);
    let mut file: Value = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
    let account = file["accounts"].as_object_mut().unwrap().values_mut().next().unwrap();
    account["client_version"] = json!("0.1.0");
    account["ids"] = json!(["gpt-6-astra"]);
    std::fs::write(&cache, serde_json::to_vec(&file).unwrap()).unwrap();

    let gateway = load();
    assert_eq!(ids(&gateway).await, ["gpt-6-astra"]);
    assert!(gateway.refresh_stale_models(hour).await.is_empty());
    assert_eq!(ids(&gateway).await, ["gpt-6-astra", "gpt-6.2-astra"]);
}

#[tokio::test]
async fn codex_sees_only_the_reasoning_levels_its_version_reads() {
    // Reference: CLIProxyAPI d059100f. Persistent needs Codex 0.177 and its instructions and turn budget.
    let models = Router::new().route(
        "/models",
        get(|| async {
            let levels = |efforts: &[&str]| efforts.iter().map(|effort| json!({"effort": effort})).collect::<Vec<_>>();
            let all = ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"];
            Json(json!({"models":[
                {"slug":"gpt-6.3-astra","default_reasoning_level":"persistent","supported_reasoning_levels":levels(&all),
                 "model_messages":{"persistent_instructions":"keep going","persistent_turn_budget":{"budget_seconds":3600}}},
                {"slug":"gpt-5.5","default_reasoning_level":"medium","supported_reasoning_levels":levels(&all),
                 "model_messages":{}}
            ]}))
        }),
    );
    let upstream = start_with(vec![], models).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    assert!(gateway.refresh_models().await.is_empty());
    let efforts = |list: &Value, slug: &str| {
        let entry = list["models"].as_array().unwrap().iter().find(|model| model["slug"] == slug).unwrap().clone();
        let levels = entry["supported_reasoning_levels"].as_array().unwrap();
        let efforts = levels.iter().map(|level| level["effort"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        (efforts, entry["default_reasoning_level"].clone())
    };

    let current = get_json(&gateway, "/v1/models?client_version=0.177.1").await;
    let (astra, default) = efforts(&current, "gpt-6.3-astra");
    assert_eq!(astra, ["low", "medium", "high", "xhigh", "max", "ultra", "persistent"]);
    assert_eq!(default, "low", "a mode is never the default");
    // Without its instructions and turn budget, Persistent is left out.
    assert_eq!(efforts(&current, "gpt-5.5").0, ["low", "medium", "high", "xhigh", "max", "ultra"]);

    let older = get_json(&gateway, "/v1/models?client_version=0.169.0").await;
    assert_eq!(efforts(&older, "gpt-6.3-astra").0, ["low", "medium", "high", "xhigh", "max", "ultra"]);
    let legacy = get_json(&gateway, "/v1/models?client_version=0.140.2").await;
    let (levels, default) = efforts(&legacy, "gpt-5.5");
    assert_eq!(levels, ["low", "medium", "high", "xhigh"]);
    assert_eq!(default, "medium");
}

#[tokio::test]
async fn account_checks_read_without_generating() {
    let upstream = upstream().await;
    let client = proxi::gateway::http_client().unwrap();
    let key = Credentials::api_key("sk-key").unwrap();
    // The OpenAI list leaves out the embedding model.
    assert_eq!(OpenAiApi::with_endpoint(&upstream.url).check(&client, &key).await.unwrap(), ["2 models available"]);
    assert_eq!(AnthropicApi::with_endpoint(&upstream.url).check(&client, &key).await.unwrap(), ["2 models available"]);
    let claude = AnthropicOAuth::with_endpoints(&upstream.url, format!("{}/token", upstream.url));
    assert_eq!(
        claude.check(&client, &credentials("ready")).await.unwrap(),
        ["signed in as test@example.invalid", "2 models available"]
    );
    assert!(upstream.received().is_empty());
}

#[tokio::test]
async fn a_built_codex_entry_never_inherits_audio_from_its_template() {
    // Reference: CLIProxyAPI 4c9f73cd. A model that names no inputs reads only what any template guesses safely.
    let models = Router::new()
        .route(
            "/models",
            get(|| async {
                Json(json!({"models":[{"slug":"gpt-audio-template","visibility":"list","supports_image_detail_original":true,
                    "input_modalities":["text","image","audio","video"]}]}))
            }),
        )
        .route(
            "/v1/models",
            get(|| async {
                Json(json!({"data":[{"id":"claude-audio-fallback","type":"model","display_name":"Claude Sonnet 4.6"}],
                    "has_more":false}))
            }),
        );
    let upstream = start_with(vec![], models).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready"), ("anthropic-api", "sk-ant-api-key")], "");
    assert!(gateway.refresh_models().await.is_empty());
    let codex = get_json(&gateway, "/v1/models?client_version=0.177.1").await;
    let entry = |slug: &str| codex["models"].as_array().unwrap().iter().find(|model| model["slug"] == slug).cloned();
    let public = get_json(&gateway, "/v1/models/gpt-audio-template").await;
    assert_eq!(public["input_modalities"], json!(["text", "image", "audio", "video"]));
    // ChatGPT's own entry is served unchanged.
    assert_eq!(entry("gpt-audio-template").unwrap()["input_modalities"], json!(["text", "image", "audio", "video"]));
    let claude = entry("claude-audio-fallback").unwrap();
    assert_eq!(claude["input_modalities"], json!(["text", "image"]));
    assert_eq!(claude["supports_image_detail_original"], false);
}
