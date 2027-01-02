//! Accounts imported from Codex's or Claude Code's own file share the login with that client.

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use common::jwt;
use proxi::auth::{Account, Store};
use proxi::providers::{AnthropicOAuth, OpenAiOAuth, Provider};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};

/// A token endpoint that rotates every refresh token it is given, recording each request body.
async fn token_server(requests: Arc<Mutex<Vec<String>>>) -> common::Server {
    let router = Router::new()
        .route(
            "/token",
            post(move |body: String| {
                let requests = requests.clone();
                async move {
                    requests.lock().unwrap().push(body);
                    let access = jwt(json!({"exp": (Utc::now() + Duration::hours(8)).timestamp()}));
                    Json(json!({
                        "access_token": access, "refresh_token": "rotated", "expires_in": 28800,
                        "refresh_token_expires_in": 2_592_000, "id_token": jwt(json!({"email":"new@example.invalid"})),
                        "scope": "user:inference user:plugins user:profile",
                    }))
                }
            }),
        )
        .route(
            "/api/oauth/profile",
            get(|| async { Json(json!({"account":{"uuid":"account-1","email":"test@example.invalid"}})) }),
        );
    common::serve(router).await
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn claude_file(dir: &Path, access: &str, refresh: &str, expires_in: Duration) -> std::path::PathBuf {
    let path = dir.join(".credentials.json");
    std::fs::write(
        &path,
        json!({
            "claudeAiOauth": {
                "accessToken": access, "refreshToken": refresh,
                "expiresAt": (Utc::now() + expires_in).timestamp_millis(),
                "refreshTokenExpiresAt": (Utc::now() + Duration::days(3)).timestamp_millis(),
                "scopes": ["user:inference", "user:plugins", "user:profile"],
                "subscriptionType": "max", "rateLimitTier": "default_claude_max_20x"
            },
            "mcpOAuth": {"server": {"accessToken": "unrelated"}}
        })
        .to_string(),
    )
    .unwrap();
    path
}

#[tokio::test]
async fn a_shared_claude_login_is_refreshed_under_claude_codes_lock_and_written_back() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let server = token_server(requests.clone()).await;
    let url = server.url.clone();
    let claude = tempfile::tempdir().unwrap();
    let file = claude_file(claude.path(), "old", "first", Duration::minutes(1));
    let auth = tempfile::tempdir().unwrap();
    let store = Store::new(auth.path());
    let provider: Arc<dyn Provider> = Arc::new(AnthropicOAuth::with_endpoints(&url, format!("{url}/token")));
    let record = store.import(provider.as_ref(), &file, Some("claude")).unwrap();
    assert_eq!(record.link.as_ref().unwrap().path, std::fs::canonicalize(&file).unwrap());

    // Claude Code is refreshing: proxi waits for its lock instead of spending the same token.
    let lock = claude.path().join(".oauth_refresh.lock");
    std::fs::create_dir(&lock).unwrap();
    let release = {
        let lock = lock.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(600));
            std::fs::remove_dir(&lock).unwrap();
        })
    };
    let account = Arc::new(Account::new(record, provider, store.clone()));
    let client = proxi::gateway::http_client().unwrap();
    let started = std::time::Instant::now();
    let credentials = account.credentials(&client, None).await.unwrap();
    release.join().unwrap();
    assert!(started.elapsed() >= std::time::Duration::from_millis(500));
    assert_eq!(credentials.refresh_token.unwrap().expose(), "rotated");
    // The refresh asked for the scopes Claude Code was granted, including ones proxi does not ask for itself.
    let body: Value = serde_json::from_str(&requests.lock().unwrap()[0]).unwrap();
    assert_eq!(body["refresh_token"], "first");
    assert_eq!(body["scope"], "user:inference user:plugins user:profile");

    // Claude Code's file has the new login in its own format, with everything else kept.
    let native = read(&file);
    let tokens = &native["claudeAiOauth"];
    assert_eq!(tokens["refreshToken"], "rotated");
    assert_eq!(tokens["accessToken"], credentials.access_token.expose());
    assert!(tokens["expiresAt"].as_i64().unwrap() > (Utc::now() + Duration::hours(7)).timestamp_millis());
    assert!(tokens["refreshTokenExpiresAt"].as_i64().unwrap() > (Utc::now() + Duration::days(29)).timestamp_millis());
    assert_eq!(tokens["subscriptionType"], "max");
    assert_eq!(native["mcpOAuth"]["server"]["accessToken"], "unrelated");
    assert!(
        !lock.exists()
            && !Path::new(&format!("{}.lock", std::fs::canonicalize(claude.path()).unwrap().display())).exists()
    );

    // Later Claude Code refreshes on its own. When the upstream rejects proxi's token, proxi takes the new one.
    claude_file(claude.path(), "from-claude-code", "claude-code-refresh", Duration::hours(8));
    let rejected = credentials.access_token.expose().to_string();
    let credentials = account.credentials(&client, Some(&rejected)).await.unwrap();
    assert_eq!(credentials.access_token.expose(), "from-claude-code");
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(store.read("claude").unwrap().credentials.refresh_token.unwrap().expose(), "claude-code-refresh");
}

#[tokio::test]
async fn a_shared_login_is_not_refreshed_while_its_file_cannot_be_read() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let server = token_server(requests.clone()).await;
    let url = server.url.clone();
    let claude = tempfile::tempdir().unwrap();
    let file = claude_file(claude.path(), "old", "first", Duration::minutes(1));
    let auth = tempfile::tempdir().unwrap();
    let store = Store::new(auth.path());
    let provider: Arc<dyn Provider> = Arc::new(AnthropicOAuth::with_endpoints(&url, format!("{url}/token")));
    let record = store.import(provider.as_ref(), &file, Some("claude")).unwrap();
    let account = Arc::new(Account::new(record, provider, store.clone()));
    let client = proxi::gateway::http_client().unwrap();

    // Half a file, as while Claude Code writes it. Proxi cannot tell whether Claude Code has refreshed.
    let whole = std::fs::read(&file).unwrap();
    std::fs::write(&file, &whole[..whole.len() / 2]).unwrap();
    assert!(account.credentials(&client, None).await.is_err());
    assert!(requests.lock().unwrap().is_empty());

    // Once the file reads again, the refresh goes through and Claude Code gets the new tokens.
    std::fs::write(&file, &whole).unwrap();
    let credentials = account.credentials(&client, None).await.unwrap();
    assert_eq!(credentials.refresh_token.unwrap().expose(), "rotated");
    assert_eq!(read(&file)["claudeAiOauth"]["refreshToken"], "rotated");
}

#[tokio::test]
async fn a_shared_codex_login_is_written_back_for_codex_to_reload() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let server = token_server(requests.clone()).await;
    let url = server.url.clone();
    let codex = tempfile::tempdir().unwrap();
    let file = codex.path().join("auth.json");
    let access = jwt(json!({"exp": (Utc::now() + Duration::hours(1)).timestamp()}));
    let identity =
        jwt(json!({"email":"old@example.invalid","https://api.openai.com/auth":{"chatgpt_account_id":"account-1"}}));
    std::fs::write(
        &file,
        json!({"auth_mode":"chatgpt","OPENAI_API_KEY":null,"last_refresh":"2026-10-01T00:00:00Z",
               "tokens":{"id_token":identity,"access_token":access,"refresh_token":"first","account_id":"account-1"}})
        .to_string(),
    )
    .unwrap();
    let auth = tempfile::tempdir().unwrap();
    let store = Store::new(auth.path());
    let provider: Arc<dyn Provider> = Arc::new(OpenAiOAuth::with_endpoints(&url, format!("{url}/token")));
    let record = store.import(provider.as_ref(), &file, Some("chatgpt")).unwrap();
    let account = Arc::new(Account::new(record, provider.clone(), store.clone()));
    let client = proxi::gateway::http_client().unwrap();

    // The token expires within the renewal lead, so proxi refreshes it and hands the result to Codex.
    assert!(account.renew(&client, provider.refresh_lead().unwrap()).await.unwrap());
    let native = read(&file);
    assert_eq!(native["tokens"]["refresh_token"], "rotated");
    assert_ne!(native["tokens"]["access_token"], access);
    assert_ne!(native["tokens"]["id_token"], identity);
    assert_eq!(native["tokens"]["account_id"], "account-1");
    assert!(native["OPENAI_API_KEY"].is_null() && native["auth_mode"] == "chatgpt");
    assert!(native["last_refresh"].as_str().unwrap() > "2026-10-02");

    // A file that now holds another account is left alone and not adopted.
    let mut other = native.clone();
    other["tokens"]["account_id"] = "account-2".into();
    other["tokens"]["refresh_token"] = "someone-else".into();
    std::fs::write(&file, other.to_string()).unwrap();
    let rejected = account.credentials(&client, None).await.unwrap().access_token.expose().to_string();
    let credentials = account.credentials(&client, Some(&rejected)).await.unwrap();
    assert_ne!(credentials.refresh_token.unwrap().expose(), "someone-else");
    // Codex keeps the other account's login, and the account no longer shares one with it.
    assert_eq!(read(&file), other);
    assert!(store.read("chatgpt").unwrap().link.is_none());
    let rejected = credentials.access_token.expose().to_string();
    account.credentials(&client, Some(&rejected)).await.unwrap();
    assert_eq!(read(&file), other);
}

#[tokio::test]
async fn signing_in_again_in_codex_brings_back_an_account_whose_login_failed() {
    let codex = tempfile::tempdir().unwrap();
    let file = codex.path().join("auth.json");
    let identity = jwt(json!({"https://api.openai.com/auth":{"chatgpt_account_id":"account-1"}}));
    let login = |access: &str, refresh: &str| {
        json!({"auth_mode":"chatgpt","tokens":{"id_token":identity,"access_token":access,"refresh_token":refresh,
               "account_id":"account-1"}})
    };
    std::fs::write(&file, login("revoked", "dead").to_string()).unwrap();
    let token = Router::new()
        .route("/token", post(|| async { (StatusCode::BAD_REQUEST, Json(json!({"error":"invalid_grant"}))) }));
    let revoked = common::reply(|_, _| common::status(401, json!({"error":{"message":"revoked"}})));
    let upstream = common::start_with(vec![("revoked", revoked), ("fresh", common::chatgpt())], token).await;
    let auth = tempfile::tempdir().unwrap();
    let store = Store::new(auth.path());
    let registry = common::registry(&upstream.url);
    store.import(registry.get("openai-oauth").unwrap().as_ref(), &file, Some("chatgpt")).unwrap();
    let gateway = Gateway::load(registry, store, Settings::default()).unwrap();
    let question = json!({"model":"gpt-5.4","input":"question"});

    // The token is revoked and its refresh fails, so later requests get 401 instead of a fake 429 cooldown.
    let (status, _, _) = common::call(&gateway, "/v1/responses", question.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, headers, text) = common::call(&gateway, "/v1/responses", question.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");
    assert!(text.contains("sign in again"), "{text}");
    assert!(!headers.contains_key("retry-after"), "{headers:?}");

    // The user signs in again in Codex. Upkeep reads the new login, and the account serves at once.
    std::fs::write(&file, login("fresh", "second").to_string()).unwrap();
    gateway.renew_tokens().await;
    let (status, _, text) = common::call(&gateway, "/v1/responses", question).await;
    assert_eq!(status, StatusCode::OK, "{text}");
}

#[tokio::test]
async fn tokens_the_client_wrote_during_a_refresh_are_not_overwritten() {
    // Codex has no lock, so it can refresh while proxi does. Its newer tokens then stay in its file.
    let codex = tempfile::tempdir().unwrap();
    let file = codex.path().join("auth.json");
    let identity = jwt(json!({"https://api.openai.com/auth":{"chatgpt_account_id":"account-1"}}));
    let login = |refresh: &str| {
        json!({"auth_mode":"chatgpt","tokens":{"id_token":identity,"access_token":format!("access-{refresh}"),
               "refresh_token":refresh,"account_id":"account-1"}})
    };
    std::fs::write(&file, login("first").to_string()).unwrap();
    let router = Router::new().route(
        "/token",
        post({
            let (file, from_codex) = (file.clone(), login("from-codex"));
            move || async move {
                std::fs::write(&file, from_codex.to_string()).unwrap();
                Json(json!({"access_token":"proxi-access","refresh_token":"rotated","expires_in":3600}))
            }
        }),
    );
    let server = common::serve(router).await;
    let url = server.url.clone();

    let auth = tempfile::tempdir().unwrap();
    let store = Store::new(auth.path());
    let provider: Arc<dyn Provider> = Arc::new(OpenAiOAuth::with_endpoints(&url, format!("{url}/token")));
    let record = store.import(provider.as_ref(), &file, Some("chatgpt")).unwrap();
    let account = Arc::new(Account::new(record, provider, store.clone()));
    let client = proxi::gateway::http_client().unwrap();
    account.credentials(&client, Some("access-first")).await.unwrap();
    assert_eq!(read(&file), login("from-codex"));
}

#[tokio::test]
async fn a_failed_profile_lookup_keeps_the_rotated_claude_tokens() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new()
        .route(
            "/token",
            post({
                let requests = requests.clone();
                move |body: String| async move {
                    requests.lock().unwrap().push(body);
                    Json(json!({"access_token":"new-access","refresh_token":"rotated","expires_in":28800}))
                }
            }),
        )
        .route("/api/oauth/profile", get(|| async { "not json" }));
    let server = common::serve(router).await;
    let url = server.url.clone();

    // Without .claude.json beside it, the login has no account identity, so the refresh also asks for the profile.
    let claude = tempfile::tempdir().unwrap();
    let file = claude_file(claude.path(), "old", "first", Duration::minutes(1));
    let auth = tempfile::tempdir().unwrap();
    let store = Store::new(auth.path());
    let provider: Arc<dyn Provider> = Arc::new(AnthropicOAuth::with_endpoints(&url, format!("{url}/token")));
    let record = store.import(provider.as_ref(), &file, Some("claude")).unwrap();
    assert!(record.credentials.account_id.is_none());
    let account = Arc::new(Account::new(record, provider, store.clone()));
    let client = proxi::gateway::http_client().unwrap();

    let credentials = account.credentials(&client, None).await.unwrap();
    assert_eq!(credentials.access_token.expose(), "new-access");
    assert_eq!(store.read("claude").unwrap().credentials.refresh_token.unwrap().expose(), "rotated");
    assert_eq!(read(&file)["claudeAiOauth"]["refreshToken"], "rotated");
    // The missing identity is looked up again later, not on every request.
    account.credentials(&client, None).await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[test]
fn proxi_keeps_claude_codes_lock_fresh_while_it_holds_it() {
    let claude = tempfile::tempdir().unwrap();
    let file = claude_file(claude.path(), "a", "r", Duration::hours(1));
    let link = proxi::auth::native::Link::detect(&file, &read(&file)).unwrap();
    let path = std::fs::canonicalize(claude.path()).unwrap().join(".oauth_refresh.lock");
    let modified = || std::fs::metadata(&path).unwrap().modified().unwrap();

    // Like proper-lockfile, the holder touches the lock every five seconds, so a long refresh never looks stale.
    let lock = link.lock().unwrap();
    let taken = modified();
    std::thread::sleep(std::time::Duration::from_millis(5500));
    assert!(modified() > taken);
    drop(lock);
    assert!(!path.exists());

    // A lock another process took over after proxi's went stale is theirs: proxi leaves it in place.
    let lock = link.lock().unwrap();
    std::fs::remove_dir(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    std::fs::File::open(&path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(1))
        .unwrap();
    drop(lock);
    assert!(path.exists());
}

#[test]
fn tokens_claude_code_wrote_in_the_same_millisecond_are_not_older() {
    let claude = tempfile::tempdir().unwrap();
    let file = claude_file(claude.path(), "from-claude-code", "claude-code-refresh", Duration::hours(8));
    let link = proxi::auth::native::Link::detect(&file, &read(&file)).unwrap();
    let provider = AnthropicOAuth::default();
    // proxi keeps expiry to the nanosecond; Claude Code's file has the same instant to the millisecond.
    let mut known = provider.import_credentials(read(&file)).unwrap();
    known.access_token = proxi::auth::Secret::new("proxi");
    known.refresh_token = Some(proxi::auth::Secret::new("proxi-refresh"));
    known.expires_at = known.expires_at.map(|time| time + Duration::microseconds(500));
    assert!(matches!(link.read(&provider, &known).unwrap(), proxi::auth::native::Reading::Newer(_)));
}

#[test]
fn only_native_client_files_are_shared() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    let file = dir.path().join("cliproxyapi.json");
    std::fs::write(&file, json!({"type":"codex","access_token":"a","refresh_token":"r"}).to_string()).unwrap();
    let record = store.import(&OpenAiOAuth::default(), &file, Some("copy")).unwrap();
    assert!(record.link.is_none());
}
