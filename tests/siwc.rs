//! Sign in with ChatGPT: dynamic registration, its token requests, and requests on the public Responses API.

mod common;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use common::{call, chatgpt, credentials, gateway, jwt, reply, request, responses_hello, send, serve, start, status};
use proxi::auth::oauth::Login;
use proxi::auth::{Credentials, Secret};
use proxi::providers::{OpenAiSiwc, Provider};
use serde_json::{Value, json};

type Seen = Arc<Mutex<Vec<BTreeMap<String, String>>>>;

/// A token endpoint that records each form it receives. The code or refresh token picks the answer.
async fn token_endpoint() -> (common::Server, Seen) {
    let seen = Seen::default();
    let router = Router::new().route(
        "/token",
        post({
            let seen = seen.clone();
            move |Form(form): Form<BTreeMap<String, String>>| async move {
                seen.lock().unwrap().push(form.clone());
                let identity = jwt(json!({
                    "email":"test@example.invalid",
                    "https://api.openai.com/auth":{"chatgpt_account_id":"account"}
                }));
                let plan = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
                match form.get("code").or(form.get("refresh_token")).map(String::as_str) {
                    Some("granted") => {
                        Json(json!({"access_token":"plan","refresh_token":"refresh","id_token":identity,
                        "token_type":"Bearer","expires_in":3600,"scope":plan}))
                        .into_response()
                    }
                    Some("identity-only") => Json(json!({"access_token":"plan","refresh_token":"refresh",
                        "token_type":"Bearer","expires_in":3600,"scope":"openid profile email offline_access"}))
                    .into_response(),
                    // A refresh may leave the unchanged scope out, and rotates the refresh token.
                    Some("refresh") => Json(json!({"access_token":"renewed","refresh_token":"rotated",
                        "token_type":"Bearer","expires_in":3600}))
                    .into_response(),
                    _ => (StatusCode::BAD_REQUEST, Json(json!({"error":"refresh_token_invalidated"}))).into_response(),
                }
            }
        }),
    );
    (serve(router).await, seen)
}

fn provider(url: &str) -> OpenAiSiwc {
    OpenAiSiwc::with_endpoints(url, format!("{url}/token"))
}

#[tokio::test]
async fn sign_in_registers_proxi_and_exchanges_the_code_with_the_issued_client() {
    let (server, seen) = token_endpoint().await;
    let provider = provider(&server.url);
    let client = proxi::gateway::http_client().unwrap();
    let login = Login::new(&provider.oauth().unwrap()).unwrap();
    let query: BTreeMap<String, String> = url::Url::parse(&login.url).unwrap().query_pairs().into_owned().collect();
    assert!(login.url.starts_with("https://auth.openai.com/api/accounts/authorize?"));
    assert_eq!(query["client_id"], "dynamic_agent_client");
    assert_eq!(query["agent_name_hint"], "proxi");
    assert_eq!(query["resource"], "https://api.openai.com/v1");
    assert_eq!(query["redirect_uri"], "http://127.0.0.1:1455/auth/callback");
    assert_eq!(query["scope"], "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct");
    assert_eq!(query["code_challenge_method"], "S256");
    assert!(!query["nonce"].is_empty());

    let callback = |code: &str, client: &str| {
        login
            .authorization_from_redirect(&format!(
                "http://127.0.0.1:1455/auth/callback?code={code}{client}&state={}",
                login.state
            ))
            .unwrap()
    };
    let credentials = provider
        .exchange(&client, &callback("granted", "&client_id=app_issued"), &login.verifier, &login.state)
        .await
        .unwrap();
    assert_eq!(credentials.client_id.as_deref(), Some("app_issued"));
    assert_eq!(credentials.access_token.expose(), "plan");
    assert_eq!(credentials.refresh_token.as_ref().unwrap().expose(), "refresh");
    assert_eq!(credentials.account_id.as_deref(), Some("account"));
    assert_eq!(credentials.email.as_deref(), Some("test@example.invalid"));
    let form = seen.lock().unwrap()[0].clone();
    assert_eq!(form["grant_type"], "authorization_code");
    assert_eq!(form["client_id"], "app_issued");
    assert_eq!(form["code_verifier"], login.verifier);
    assert_eq!(form["redirect_uri"], "http://127.0.0.1:1455/auth/callback");
    assert_eq!(form["resource"], "https://api.openai.com/v1");

    // Registration that did not finish leaves no client to exchange the code with.
    for client_id in ["", "&client_id=dynamic_agent_client"] {
        let error = provider
            .exchange(&client, &callback("granted", client_id), &login.verifier, &login.state)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("registering"), "{error}");
    }
    assert_eq!(seen.lock().unwrap().len(), 1);
    // A sign-in without plan usage cannot serve requests.
    let error = provider
        .exchange(&client, &callback("identity-only", "&client_id=app_issued"), &login.verifier, &login.state)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("plan usage"), "{error}");
}

/// Reference: CLIProxyAPI 518b5cfe. The account keeps its registration, and the callback may leave the client out.
#[tokio::test]
async fn signing_in_again_reuses_the_issued_client() {
    let (server, seen) = token_endpoint().await;
    let provider = provider(&server.url);
    let dir = tempfile::tempdir().unwrap();
    let store = proxi::auth::Store::new(dir.path().join("accounts"));
    let accounts = proxi::accounts::Accounts::new(store.clone(), dir.path().join("config.toml"));
    let email = Some("test@example.invalid".into());
    let saved = Credentials { client_id: Some("app_issued".into()), email, ..credentials("old") };
    store.insert("openai-siwc", saved, Some("plan")).unwrap();

    let login = Login::new(&accounts.sign_in(&provider, Some("plan")).unwrap().unwrap()).unwrap();
    let query: BTreeMap<String, String> = url::Url::parse(&login.url).unwrap().query_pairs().into_owned().collect();
    assert_eq!(query["client_id"], "app_issued");
    assert!(!query.contains_key("agent_name_hint"));
    let redirect = format!("http://127.0.0.1:1455/auth/callback?code=granted&state={}", login.state);
    let authorization = login.authorization_from_redirect(&redirect).unwrap();
    let client = proxi::gateway::http_client().unwrap();
    let renewed = provider.exchange(&client, &authorization, &login.verifier, &login.state).await.unwrap();
    assert_eq!(seen.lock().unwrap()[0]["client_id"], "app_issued");
    accounts.save(&provider, renewed, Some("plan")).unwrap();
    let record = store.read("plan").unwrap();
    assert_eq!(record.credentials.access_token.expose(), "plan");
    assert_eq!(record.credentials.client_id.as_deref(), Some("app_issued"));

    // A new name registers proxi as before.
    let config = accounts.sign_in(&provider, Some("other")).unwrap().unwrap();
    assert_eq!(config.client_id, "dynamic_agent_client");
}

#[tokio::test]
async fn refreshes_name_the_issued_client_and_keep_it() {
    let (server, seen) = token_endpoint().await;
    let provider = provider(&server.url);
    let client = proxi::gateway::http_client().unwrap();
    let saved = Credentials { client_id: Some("app_issued".into()), ..credentials("old") };
    let renewed = provider.refresh(&client, &saved, false).await.unwrap();
    assert_eq!(renewed.access_token.expose(), "renewed");
    assert_eq!(renewed.refresh_token.as_ref().unwrap().expose(), "rotated");
    assert_eq!(renewed.client_id.as_deref(), Some("app_issued"));
    let form = seen.lock().unwrap()[0].clone();
    assert_eq!(form["grant_type"], "refresh_token");
    assert_eq!(form["client_id"], "app_issued");
    assert_eq!(form["refresh_token"], "refresh");
    assert_eq!(form["resource"], "https://api.openai.com/v1");
    assert!(!form.contains_key("scope"));

    let dead = Credentials { refresh_token: Some(Secret::new("spent")), ..saved.clone() };
    let error = provider.refresh(&client, &dead, false).await.unwrap_err();
    assert!(error.to_string().contains("sign in again"), "{error}");
    // Without its issued client, an account cannot refresh at all.
    let unissued = Credentials { client_id: None, ..saved };
    assert!(provider.refresh(&client, &unissued, false).await.is_err());
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn requests_go_to_the_public_responses_api_with_plan_usage_rules() {
    let upstream = start(vec![("plan", reply(|_, body| responses_hello(&body)))]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-siwc", "plan")], "");
    let body = json!({"model":"gpt-5.4","instructions":"","store":true,"max_output_tokens":100,"temperature":0.2,
    "input":[
        {"role":"system","content":"be brief"},
        {"type":"message","id":"msg_1","role":"user","content":"hi"}
    ]});
    let request =
        request("/v1/responses").header("openai-organization", "org-x").body(Body::from(body.to_string())).unwrap();
    let (status, _, text) = send(&gateway, request).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("hello"), "{text}");
    let (status, _, text) = call(
        &gateway,
        "/v1/messages",
        json!({"model":"gpt-5.4","max_tokens":100,"messages":[{"role":"user","content":"hi"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");

    let received = upstream.received();
    let sent = &received[0];
    assert_eq!(sent.path, "/responses");
    assert!(sent.headers["user-agent"].to_str().unwrap().starts_with("proxi/"));
    for name in ["openai-organization", "originator", "chatgpt-account-id", "x-codex-routing-hint"] {
        assert!(!sent.headers.contains_key(name), "{name}");
    }
    assert_eq!(sent.body["store"], false);
    assert_eq!(sent.body["stream"], true);
    for field in ["instructions", "temperature"] {
        assert!(sent.body.get(field).is_none(), "{field}");
    }
    assert_eq!(sent.body["max_output_tokens"], 100);
    assert_eq!(sent.body["input"][0]["role"], "developer");
    assert!(sent.body["input"][1].get("id").is_none());
    assert_eq!(received[1].body["stream"], true);
    assert_eq!(received[1].body["store"], false);

    // A native body below the upstream's minimum is raised to it.
    let body = json!({"model":"gpt-5.4","max_output_tokens":1,"input":"hi"});
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(upstream.received()[2].body["max_output_tokens"], 16);
}

#[tokio::test]
async fn codex_subagent_tasks_and_turn_settings_become_input_plan_usage_accepts() {
    let upstream = start(vec![("plan", reply(|_, body| responses_hello(&body)))]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-siwc", "plan")], "");
    let body = json!({"model":"gpt-5.4","reasoning":{"effort":"low","summary":"auto"},
    "tools":[{"type":"function","name":"name","parameters":{"type":"object","properties":{
        "label":{"type":"string","pattern":"^\\p{L}+$"}}}}],
    "input":[
        {"type":"configuration_update","reasoning":{"effort":"High"}},
        {"type":"agent_message","author":"parent","recipient":"child",
            "content":[{"type":"encrypted_content","encrypted_content":"review the diff"}]}
    ]});
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent = &upstream.received()[0].body;
    assert_eq!(
        sent["input"],
        json!([{"type":"message","role":"user","content":[
        {"type":"input_text","text":"review the diff"}]}])
    );
    assert_eq!(sent["reasoning"], json!({"effort":"high","summary":"auto"}));
    // The public API cannot compile \p{...} classes, and rejects the whole request over one.
    assert!(sent["tools"][0]["parameters"]["properties"]["label"].get("pattern").is_none(), "{sent}");
}

#[tokio::test]
async fn a_spent_plan_rests_the_account_and_an_unsupported_request_moves_on() {
    let refusal = |status_code: u16, code: &'static str| {
        reply(move |_, _| status(status_code, json!({"error":{"code":code,"message":"refused"}})))
    };
    // Fill-first ranks accounts by name, so each request tries the plan account first.
    let upstream = start(vec![
        ("plan-spent", refusal(429, "subscription_sharing_usage_limit_exceeded")),
        ("plan-unsupported", refusal(400, "subscription_sharing_unsupported_capability")),
        ("ready", chatgpt()),
    ])
    .await;
    for (token, tries) in [("plan-spent", 1), ("plan-unsupported", 2)] {
        let accounts = [("openai-siwc", token), ("openai-oauth", "ready")];
        let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\n");
        for _ in 0..2 {
            let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"hi"})).await;
            assert_eq!(status, StatusCode::OK, "{text}");
        }
        let calls = upstream.calls();
        assert_eq!(calls.iter().filter(|call| *call == token).count(), tries, "{calls:?}");
    }
}

#[tokio::test]
async fn compaction_on_plan_usage_returns_a_replayable_capsule() {
    let upstream = start(vec![("plan", reply(|_, body| responses_hello(&body)))]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-siwc", "plan")], "");
    let (status, _, text) =
        call(&gateway, "/v1/responses/compact", json!({"model":"gpt-5.4","input":"Summarize this conversation"})).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let value: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["object"], "response.compaction");
    assert_eq!(proxi::compaction::unseal(value["output"][0]["encrypted_content"].as_str().unwrap()).unwrap(), "hello");
    assert_eq!(upstream.received()[0].path, "/responses");
    let (status, _, text) = call(
        &gateway,
        "/v1/responses",
        json!({"model":"gpt-5.4","input":[value["output"][0],{"role":"user","content":"Continue"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(upstream.received()[1].body.to_string().contains("Context summary from previous turns"));
}

#[tokio::test]
async fn the_model_list_keeps_models_meant_for_pickers() {
    let router = Router::new().route(
        "/models",
        get(|headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer plan");
            Json(json!({"models":[
                {"slug":"gpt-5.4","display_name":"GPT-5.4","visibility":"list"},
                {"slug":"gpt-internal","display_name":"Internal","visibility":"hide"}
            ]}))
        }),
    );
    let server = serve(router).await;
    let client = proxi::gateway::http_client().unwrap();
    let models = provider(&server.url).list_models(&client, &credentials("plan")).await.unwrap().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["id"], "gpt-5.4");
    assert_eq!(models[0]["display_name"], "GPT-5.4");
}

#[tokio::test]
async fn codex_web_search_skips_plan_usage_accounts() {
    let upstream = start(vec![
        ("plan", reply(|_, body| responses_hello(&body))),
        ("ready", reply(|_, _| status(200, json!({"results":[]})))),
    ])
    .await;
    // Fill-first ranks accounts by name, so the plan account would be tried first.
    let accounts = [("openai-siwc", "plan"), ("openai-oauth", "ready")];
    let (gateway, _dir) = gateway(&upstream, &accounts, "[routing]\nstrategy = \"fill-first\"\n");
    let (status, _, text) = call(&gateway, "/v1/alpha/search", json!({"model":"gpt-5.4","query":"docs"})).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(upstream.calls(), ["ready"]);
}
