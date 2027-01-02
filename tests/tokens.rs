//! Account tokens: refreshing and rotating them, renewing them in the background, and API keys that cannot be
//! refreshed.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use chrono::Utc;
use common::{
    call, chatgpt, claude_profile, credentials, gateway, registry, reply, responses_hello_events, serve, split,
    sse_body, start, start_with, status, store,
};
use proxi::auth::{Account, Credentials, Secret, Store};
use proxi::providers::{AnthropicOAuth, OpenAiOAuth, Provider};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};

/// A token endpoint that counts its refreshes and answers after `delay` with a new, rotated login.
fn token_endpoint(refreshes: &Arc<AtomicUsize>, delay: Duration) -> Router {
    let refreshes = refreshes.clone();
    Router::new().route(
        "/token",
        post(move || async move {
            refreshes.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(delay).await;
            Json(json!({"access_token":"new","refresh_token":"rotated","expires_in":3600,"account_id":"account",
                "email":"test@example.invalid"}))
        }),
    )
}

#[tokio::test]
async fn unauthorized_tokens_refresh_once_and_persist_rotation() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let expired = reply(|_, _| status(401, json!({"error":{"message":"expired"}})));
    let upstream =
        start_with(vec![("old", expired), ("new", chatgpt())], token_endpoint(&refreshes, Duration::ZERO)).await;
    let (gateway, dir) = gateway(&upstream, &[("openai-oauth", "old")], "");
    let (status, _, _) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    let saved = store(&dir).read("old").unwrap();
    assert_eq!(saved.credentials.access_token.expose(), "new");
    assert_eq!(saved.credentials.refresh_token.unwrap().expose(), "rotated");
}

#[tokio::test]
async fn a_token_rejected_after_output_began_is_refreshed_by_the_next_request() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let revoked = reply(|_, body| {
        let mut events = responses_hello_events(&body);
        events.pop();
        events.push(
            json!({"type":"response.failed","response":{"error":{"code":"invalid_api_key","message":"revoked"}}}),
        );
        split(sse_body(&events))
    });
    let upstream =
        start_with(vec![("old", revoked), ("new", chatgpt())], token_endpoint(&refreshes, Duration::ZERO)).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "old")], "");
    let (status, _, _) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_ne!(status, StatusCode::OK);
    assert_eq!(refreshes.load(Ordering::SeqCst), 0);
    // The account did not cool down, and its next request refreshes the token first.
    let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(upstream.calls(), ["old", "new"]);
}

#[tokio::test]
async fn concurrent_account_instances_do_not_refresh_the_same_rotating_token_twice() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let server = serve(token_endpoint(&refreshes, Duration::ZERO)).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let mut expired = credentials("old");
    expired.expires_at = Some(Utc::now() - chrono::Duration::hours(1));
    let record = store.insert("openai-oauth", expired, Some("account")).unwrap();
    let provider = Arc::new(OpenAiOAuth::with_endpoints(&server.url, format!("{}/token", server.url)));
    let first = Arc::new(Account::new(record.clone(), provider.clone(), store.clone()));
    let second = Arc::new(Account::new(record, provider, store.clone()));
    let client = proxi::gateway::http_client().unwrap();
    let (first, second) = tokio::join!(first.credentials(&client, None), second.credentials(&client, None));
    assert_eq!(first.unwrap().access_token.expose(), "new");
    assert_eq!(second.unwrap().access_token.expose(), "new");
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn native_claude_import_resolves_account_identity_without_spending_a_refresh_token() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let server = serve(claude_profile().merge(token_endpoint(&refreshes, Duration::ZERO))).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let provider = Arc::new(AnthropicOAuth::with_endpoints(&server.url, format!("{}/token", server.url)));
    let credentials = provider.import_credentials(json!({"claudeAiOauth":{"accessToken":"ready","refreshToken":"refresh","expiresAt":(Utc::now() + chrono::Duration::hours(1)).timestamp_millis()}})).unwrap();
    let record = store.insert(provider.id(), credentials, Some("claude")).unwrap();
    let account = Arc::new(Account::new(record, provider, store.clone()));
    let updated = account.credentials(&proxi::gateway::http_client().unwrap(), None).await.unwrap();
    assert_eq!(updated.account_id.as_deref(), Some("resolved-account"));
    assert_eq!(updated.access_token.expose(), "ready");
    assert_eq!(refreshes.load(Ordering::SeqCst), 0);
    assert_eq!(store.read("claude").unwrap().credentials.account_id, updated.account_id);
}

#[tokio::test]
async fn a_usable_token_is_served_from_memory_without_reading_the_store() {
    let upstream = start(vec![("ready", chatgpt())]).await;
    let (gateway, dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    std::fs::remove_file(store(&dir).directory().join("ready.json")).unwrap();
    let (status, _, _) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn tokens_close_to_expiry_are_renewed_in_the_background() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let upstream = start_with(vec![], token_endpoint(&refreshes, Duration::ZERO)).await;
    let (gateway, dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    // The token is valid for an hour, inside ChatGPT's one-day lead.
    gateway.renew_tokens().await;
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    let record = store(&dir).read("ready").unwrap();
    assert_eq!(record.credentials.access_token.expose(), "new");
    assert_eq!(record.credentials.refresh_token.unwrap().expose(), "rotated");
    // A token far from expiry is left alone.
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let distant = Credentials { expires_at: Some(Utc::now() + chrono::Duration::days(5)), ..credentials("ready") };
    store.insert("openai-oauth", distant, Some("ready")).unwrap();
    let gateway = Gateway::load(registry(&upstream.url), store, Settings::default()).unwrap();
    gateway.renew_tokens().await;
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn token_refresh_retries_rate_limits_but_not_server_errors_and_reports_a_dead_refresh_token() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let router = Router::new().route(
        "/token",
        post({
            let attempts = attempts.clone();
            move |Json(body): Json<Value>| async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                match body["refresh_token"].as_str() {
                    Some("limited") if attempts.load(Ordering::SeqCst) == 1 => {
                        StatusCode::TOO_MANY_REQUESTS.into_response()
                    }
                    Some("limited") => Json(json!({"access_token":"fresh","expires_in":3600})).into_response(),
                    Some("broken") => StatusCode::BAD_GATEWAY.into_response(),
                    Some("rapt") => (StatusCode::BAD_REQUEST, Json(json!({"error":"invalid_rapt"}))).into_response(),
                    Some("held") => (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":"invalid_grant","error_description":"account_on_hold",
                            "error_uri":"https://claude.ai/restricted?ref=TS-secret"})),
                    )
                        .into_response(),
                    _ => (StatusCode::BAD_REQUEST, Json(json!({"error":"invalid_grant"}))).into_response(),
                }
            }
        }),
    );
    let server = serve(router).await;
    let provider = AnthropicOAuth::with_endpoints(&server.url, format!("{}/token", server.url));
    let config = provider.oauth().unwrap();
    let standard = proxi::transport::Profile::Standard;
    let limited = Credentials { refresh_token: Some(Secret::new("limited")), ..credentials("old") };
    let tokens = proxi::auth::oauth::refresh_token(standard, &config, &limited).await.unwrap();
    assert_eq!(tokens["access_token"], "fresh");
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    // A server error may follow a rotation, so the spent token is not sent again.
    let broken = Credentials { refresh_token: Some(Secret::new("broken")), ..credentials("old") };
    assert!(proxi::auth::oauth::refresh_token(standard, &config, &broken).await.is_err());
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    let dead = Credentials { refresh_token: Some(Secret::new("dead")), ..credentials("old") };
    let error = proxi::auth::oauth::refresh_token(standard, &config, &dead).await.unwrap_err();
    assert!(matches!(error, proxi::Error::Authentication(_)), "{error:?}");
    assert!(error.to_string().contains("invalid_grant") && error.to_string().contains("sign in again"), "{error}");
    assert_eq!(attempts.load(Ordering::SeqCst), 4);
    // A Workspace session that must be reauthenticated cannot be refreshed either.
    let rapt = Credentials { refresh_token: Some(Secret::new("rapt")), ..credentials("old") };
    let error = proxi::auth::oauth::refresh_token(standard, &config, &rapt).await.unwrap_err();
    assert!(proxi::auth::oauth::is_dead_grant(&error), "{error}");
    // A held account is dead as well, but the message says why signing in again cannot help, without the reference.
    let held = Credentials { refresh_token: Some(Secret::new("held")), ..credentials("old") };
    let error = proxi::auth::oauth::refresh_token(standard, &config, &held).await.unwrap_err();
    assert!(proxi::auth::oauth::is_dead_grant(&error) && proxi::auth::oauth::is_on_hold(&error), "{error}");
    assert!(!error.to_string().contains("TS-secret") && !error.to_string().contains("sign in again"), "{error}");
}

#[tokio::test]
async fn requests_do_not_wait_for_a_background_renewal() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let upstream = start_with(vec![("ready", chatgpt())], token_endpoint(&refreshes, Duration::from_secs(1))).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let renewal = tokio::spawn({
        let gateway = gateway.clone();
        async move { gateway.renew_tokens().await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let started = std::time::Instant::now();
    let (status, _, _) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(started.elapsed() < Duration::from_millis(600), "{:?}", started.elapsed());
    renewal.await.unwrap();
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_rejected_api_key_returns_the_upstream_error_without_a_refresh() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let rejected =
        reply(|_, _| status(401, json!({"error":{"message":"Incorrect API key provided","code":"invalid_api_key"}})));
    let upstream = start_with(vec![("sk-bad", rejected)], token_endpoint(&refreshes, Duration::ZERO)).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-api", "sk-bad")], "");
    let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(text.contains("Incorrect API key provided"), "{text}");
    assert_eq!(refreshes.load(Ordering::SeqCst), 0);
    assert_eq!(upstream.calls().len(), 1);
}

/// A token endpoint that rejects every refresh token for good except `signed-in-again`, and counts its calls.
fn dead_grant_endpoint(refreshes: &Arc<AtomicUsize>) -> Router {
    let refreshes = refreshes.clone();
    Router::new().route(
        "/token",
        post(move |axum::Form(form): axum::Form<std::collections::BTreeMap<String, String>>| async move {
            refreshes.fetch_add(1, Ordering::SeqCst);
            if form["refresh_token"] == "signed-in-again" {
                return Json(json!({"access_token":"new","refresh_token":"rotated","expires_in":3600})).into_response();
            }
            (StatusCode::BAD_REQUEST, Json(json!({"error":"refresh_token_reused"}))).into_response()
        }),
    )
}

/// A login whose access token still works for another minute, which is inside every refresh lead.
fn ending(token: &str) -> Credentials {
    Credentials { expires_at: Some(Utc::now() + chrono::Duration::minutes(1)), ..credentials(token) }
}

#[tokio::test]
async fn a_refresh_token_rejected_for_good_is_not_sent_again_until_the_login_changes() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let upstream = start_with(vec![("ready", chatgpt())], dead_grant_endpoint(&refreshes)).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let record = store.insert("openai-oauth", ending("ready"), Some("ready")).unwrap();
    let provider: Arc<dyn Provider> = registry(&upstream.url).get("openai-oauth").unwrap();
    let account = Arc::new(Account::new(record, provider, store.clone()));
    let client = proxi::gateway::http_client().unwrap();
    let lead = Duration::from_secs(3600);

    let error = account.renew(&client, lead).await.unwrap_err();
    assert!(error.to_string().contains("sign in again"), "{error}");
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    // Neither upkeep nor a request spends the same token again, and the access token that works still serves.
    account.renew(&client, lead).await.unwrap_err();
    let credentials = account.credentials(&client, None).await.unwrap();
    assert_eq!(credentials.access_token.expose(), "ready");
    // An access token the upstream rejected cannot be replaced, so that request fails.
    account.credentials(&client, Some("ready")).await.unwrap_err();
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);

    // Signing in again stores another refresh token, which is tried.
    let file = dir.path().join("ready.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    saved["credentials"]["refresh_token"] = "signed-in-again".into();
    std::fs::write(&file, saved.to_string()).unwrap();
    assert!(account.renew(&client, lead).await.unwrap());
    assert_eq!(refreshes.load(Ordering::SeqCst), 2);
    assert_eq!(store.read("ready").unwrap().credentials.refresh_token.unwrap().expose(), "rotated");
}

#[tokio::test]
async fn requests_keep_using_a_working_token_whose_refresh_token_is_dead() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let upstream = start_with(vec![("ready", chatgpt())], dead_grant_endpoint(&refreshes)).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    store.insert("openai-oauth", ending("ready"), Some("ready")).unwrap();
    let gateway = Gateway::load(registry(&upstream.url), store, Settings::default()).unwrap();
    for _ in 0..3 {
        let (status, _, text) = call(&gateway, "/v1/responses", json!({"model":"gpt-5.4","input":"question"})).await;
        assert_eq!(status, StatusCode::OK, "{text}");
    }
    gateway.renew_tokens().await;
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(upstream.calls(), ["ready", "ready", "ready"]);
}

#[tokio::test]
async fn an_expired_token_with_a_dead_refresh_token_returns_401_not_a_429_cooldown() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let upstream = start_with(vec![("new", chatgpt())], dead_grant_endpoint(&refreshes)).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let expired =
        Credentials { expires_at: Some(Utc::now() - chrono::Duration::minutes(5)), ..credentials("expired-access") };
    store.insert("openai-oauth", expired, Some("dead")).unwrap();
    let gateway = Gateway::load(registry(&upstream.url), store, Settings::default()).unwrap();
    let question = json!({"model":"gpt-5.4","input":"question"});

    let (status, _, text) = call(&gateway, "/v1/responses", question.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);

    // Later requests get 401 ("sign in again") with no Retry-After rather than a fake 429 cooldown.
    for _ in 0..2 {
        let (status, headers, text) = call(&gateway, "/v1/responses", question.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");
        assert!(text.contains("sign in again"), "{text}");
        assert!(!headers.contains_key("retry-after"), "{headers:?}");
    }
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);

    // Signing in again stores a new refresh token, which upkeep syncs to bring the account back.
    let file = dir.path().join("dead.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    saved["credentials"]["refresh_token"] = "signed-in-again".into();
    std::fs::write(&file, saved.to_string()).unwrap();
    gateway.renew_tokens().await;
    let (status, _, text) = call(&gateway, "/v1/responses", question).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(upstream.calls(), ["new"]);
}

#[tokio::test]
async fn a_token_whose_capped_life_starts_inside_the_lead_is_not_renewed_again_at_once() {
    let refreshes = Arc::new(AtomicUsize::new(0));
    let upstream = start_with(vec![], token_endpoint(&refreshes, Duration::ZERO)).await;
    let (gateway, dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    // Each new token lasts an hour, well inside ChatGPT's lead of four days.
    for _ in 0..3 {
        gateway.renew_tokens().await;
    }
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    // The wait survives a restart.
    let reload = || Gateway::load(registry(&upstream.url), store(&dir), Settings::default()).unwrap();
    reload().renew_tokens().await;
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    // Half of the hour later, the token is due again.
    let file = dir.path().join("auth/ready.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    for (field, minutes) in [("refreshed_at", -31), ("expires_at", 29)] {
        saved["credentials"][field] = json!(Utc::now() + chrono::Duration::minutes(minutes));
    }
    std::fs::write(&file, saved.to_string()).unwrap();
    reload().renew_tokens().await;
    assert_eq!(refreshes.load(Ordering::SeqCst), 2);
}
