mod common;

use std::path::Path;
use std::sync::Arc;

use chrono::{Duration, Utc};
use common::jwt;
use proxi::auth::oauth::Login;
use proxi::auth::{Credentials, Secret, Store};
use proxi::providers::{AnthropicApi, AnthropicOAuth, OpenAiApi, OpenAiOAuth, Provider, Registry};
use serde_json::{Value, json};

#[test]
fn native_codex_and_go_credentials_import_to_the_same_fields() {
    let provider = OpenAiOAuth::default();
    let expiry = Utc::now() + Duration::hours(1);
    let access = jwt(json!({"exp":expiry.timestamp()}));
    let identity =
        jwt(json!({"email":"test@example.invalid","https://api.openai.com/auth":{"chatgpt_account_id":"account-1"}}));
    let native = provider.import_credentials(json!({"auth_mode":"chatgpt","tokens":{"access_token":access,"refresh_token":"refresh","id_token":identity}})).unwrap();
    let go = provider.import_credentials(json!({"type":"codex","access_token":access,"refresh_token":"refresh","account_id":"account-1","email":"test@example.invalid","expired":expiry.to_rfc3339()})).unwrap();
    assert_eq!(native.access_token.expose(), go.access_token.expose());
    assert_eq!(native.refresh_token.as_ref().unwrap().expose(), "refresh");
    assert_eq!(native.account_id, go.account_id);
    assert_eq!(native.email, go.email);
    assert_eq!(native.expires_at.unwrap().timestamp(), expiry.timestamp());
    assert!(!format!("{native:?}").contains(&access));
    assert!(!format!("{native:?}").contains("\"refresh\""));
}

#[test]
fn native_claude_and_go_credentials_import_with_millisecond_expiry() {
    let provider = AnthropicOAuth::default();
    let expiry = Utc::now() + Duration::hours(1);
    let native = provider.import_credentials(json!({"claudeAiOauth":{"accessToken":"access","refreshToken":"refresh","expiresAt":expiry.timestamp_millis()}})).unwrap();
    let go = provider.import_credentials(json!({"type":"claude","access_token":"access","refresh_token":"refresh","expired":expiry.to_rfc3339(),"account_uuid":"account-2","claude_device_ids":["a".repeat(64)]})).unwrap();
    assert_eq!(native.access_token.expose(), go.access_token.expose());
    assert_eq!(native.expires_at.unwrap().timestamp_millis(), expiry.timestamp_millis());
    assert_eq!(go.device_id.as_deref(), Some("a".repeat(64).as_str()));
    assert_eq!(native.device_id.as_ref().unwrap().len(), 64);
}

#[test]
fn wrong_provider_and_api_key_only_files_are_rejected() {
    let openai = OpenAiOAuth::default();
    assert!(openai.import_credentials(json!({"type":"claude","access_token":"wrong"})).is_err());
    assert!(openai.import_credentials(json!({"auth_mode":"apikey","OPENAI_API_KEY":"not-a-subscription"})).is_err());
    assert!(AnthropicOAuth::default().import_credentials(json!({"type":"codex","access_token":"wrong"})).is_err());
}

#[test]
fn imports_preserve_the_source_and_refuse_to_overwrite_an_existing_account() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("auth.json");
    let raw = br#"{"tokens":{"access_token":"access","refresh_token":"refresh"}}"#;
    std::fs::write(&source, raw).unwrap();
    let store = Store::new(dir.path().join("owned"));
    let provider = OpenAiOAuth::default();
    store.import(&provider, &source, Some("work")).unwrap();
    assert_eq!(std::fs::read(&source).unwrap(), raw);
    assert!(store.import(&provider, &source, Some("work")).is_err());
    assert!(store.import(&provider, &source, Some("../escape")).is_err());
    assert_eq!(store.list().unwrap().len(), 1);
    assert_eq!(store.read("work").unwrap().provider, "openai-oauth");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(store.directory()).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(store.directory().join("work.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }
    store.remove("work").unwrap();
    assert!(store.list().unwrap().is_empty());
}

#[test]
fn a_login_already_saved_is_not_imported_again() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("owned"));
    let write = |name: &str, value: Value| {
        let path = dir.path().join(name);
        std::fs::write(&path, value.to_string()).unwrap();
        path
    };
    let codex = |refresh: &str, email: &str| {
        let identity = jwt(json!({"email":email,"https://api.openai.com/auth":{"chatgpt_account_id":"workspace"}}));
        json!({"tokens":{"access_token":format!("access-{refresh}"),"refresh_token":refresh,"id_token":identity}})
    };
    let openai = OpenAiOAuth::default();
    store.import(&openai, &write("auth.json", codex("first", "a@example.invalid")), Some("work")).unwrap();

    // A copy of the file, and a separate login to the same account, are both the saved account.
    let copy = write("copy.json", codex("first", "a@example.invalid"));
    let error = store.import(&openai, &copy, None).unwrap_err().to_string();
    assert_eq!(error, "this login is already saved as work");
    assert!(store.import(&openai, &write("again.json", codex("second", "a@example.invalid")), None).is_err());
    // Another member of the same ChatGPT workspace is a different account.
    store.import(&openai, &write("member.json", codex("third", "b@example.invalid")), Some("member")).unwrap();

    // An API key is one login whichever provider it was saved under.
    let key = write("key.json", json!({"api_key":"sk-same"}));
    store.import(&proxi::providers::OpenAiApi::default(), &key, Some("key")).unwrap();
    assert!(store.import(&proxi::providers::AnthropicApi::default(), &key, None).is_err());

    // Claude Code keeps the account beside its directory, in .claude.json.
    let home = tempfile::tempdir().unwrap();
    let claude = home.path().join(".claude");
    std::fs::create_dir(&claude).unwrap();
    std::fs::write(
        home.path().join(".claude.json"),
        json!({"oauthAccount":{"accountUuid":"claude-account","emailAddress":"a@example.invalid"}}).to_string(),
    )
    .unwrap();
    let native = claude.join(".credentials.json");
    std::fs::write(&native, json!({"claudeAiOauth":{"accessToken":"a","refreshToken":"r"}}).to_string()).unwrap();
    let anthropic = AnthropicOAuth::default();
    let record = store.import(&anthropic, &native, Some("claude")).unwrap();
    assert_eq!(record.credentials.account_id.as_deref(), Some("claude-account"));
    assert_eq!(record.credentials.email.as_deref(), Some("a@example.invalid"));
    let signed_in =
        write("claude.json", json!({"access_token":"b","refresh_token":"s","account_uuid":"claude-account"}));
    assert!(store.import(&anthropic, &signed_in, None).is_err());
    assert_eq!(store.list().unwrap().len(), 4);
}

#[test]
fn a_sign_in_to_a_login_already_saved_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let key = Credentials::api_key("sk-same").unwrap();
    store.insert("openai-api", key.clone(), Some("key")).unwrap();
    let error = store.refuse_held("anthropic-api", &key, None).unwrap_err().to_string();
    assert_eq!(error, "this login is already saved as key");
    assert!(store.refuse_held("openai-api", &Credentials::api_key("sk-other").unwrap(), None).is_ok());

    // A new browser sign-in to a saved account brings new tokens but the same account.
    let login = |token: &str, email: &str| Credentials {
        access_token: Secret::new(token),
        refresh_token: Some(Secret::new(format!("refresh-{token}"))),
        account_id: Some("account".into()),
        email: Some(email.into()),
        ..Credentials::default()
    };
    store.insert("openai-oauth", login("first", "a@example.invalid"), Some("work")).unwrap();
    assert!(store.refuse_held("openai-oauth", &login("second", "a@example.invalid"), None).is_err());
    assert!(store.refuse_held("openai-oauth", &login("third", "b@example.invalid"), None).is_ok());
}

#[test]
fn pkce_uses_s256_and_rejects_wrong_or_missing_state() {
    let config = OpenAiOAuth::default().oauth().unwrap();
    let login = Login::new(&config).unwrap();
    let url = url::Url::parse(&login.url).unwrap();
    let pairs = url.query_pairs().into_owned().collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(pairs["code_challenge_method"], "S256");
    assert_ne!(pairs["code_challenge"], login.verifier);
    assert!(login.code_from_redirect("http://localhost:1455/auth/callback?code=code").is_err());
    assert!(login.code_from_redirect("http://localhost:1455/auth/callback?code=code&state=wrong").is_err());
    assert_eq!(
        login
            .code_from_redirect(&format!("http://localhost:1455/auth/callback?code=code&state={}", login.state))
            .unwrap(),
        "code"
    );
    assert_eq!(login.code_from_redirect(&format!("code#{}", login.state)).unwrap(), "code");
}

#[test]
fn registry_rejects_duplicate_providers_without_replacing_them() {
    let mut registry = Registry::builtins();
    assert!(registry.register(Arc::new(OpenAiOAuth::default())).is_err());
    assert_eq!(registry.get("openai-oauth").unwrap().id(), "openai-oauth");
}

#[test]
fn stored_records_require_matching_names_and_a_known_version() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    std::fs::write(
        dir.path().join("wrong.json"),
        br#"{"version":1,"id":"different","provider":"openai-oauth","credentials":{"access_token":"access"}}"#,
    )
    .unwrap();
    assert!(store.read("wrong").is_err());
    assert!(store.read("../../outside").is_err());
}

#[test]
fn import_errors_do_not_contain_token_values() {
    let provider = OpenAiOAuth::default();
    let error = provider.import_credentials(json!({"OPENAI_API_KEY":"secret-value"})).unwrap_err();
    assert!(!error.to_string().contains("secret-value"));
    let store = Store::new(Path::new("/nonexistent/proxi/test"));
    let record = Credentials { access_token: Secret::new("secret-value"), ..Credentials::default() };
    assert!(store.insert(provider.id(), record, Some("../bad-name")).is_err());
}

#[test]
fn dynamic_registration_callback_keeps_the_issued_client_id_and_checks_state() {
    let config = OpenAiOAuth::default().oauth().unwrap();
    let login = Login::new(&config).unwrap();
    let authorization = login
        .authorization_from_redirect(&format!(
            "http://127.0.0.1:1455/auth/callback?code=code&client_id=issued-client&state={}",
            login.state
        ))
        .unwrap();
    assert_eq!(authorization.client_id.as_deref(), Some("issued-client"));
    assert_eq!(authorization.code, "code");
    assert!(
        login
            .authorization_from_redirect(
                "http://127.0.0.1:1455/auth/callback?code=code&client_id=issued-client&state=wrong"
            )
            .is_err()
    );
}

#[test]
fn default_account_names_count_up_from_the_provider_id() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    let key = || proxi::auth::Credentials::api_key("sk-test").unwrap();
    assert_eq!(store.insert("openai-api", key(), None).unwrap().id, "openai-api");
    assert_eq!(store.insert("openai-api", key(), None).unwrap().id, "openai-api-2");
    assert!(store.contains("openai-api-2"));
    assert_eq!(store.available_name("openai-api"), "openai-api-3");
}

#[test]
fn api_key_providers_import_keys_and_reject_subscription_tokens() {
    let anthropic = AnthropicApi::default();
    let credentials = anthropic.import_credentials(json!({"ANTHROPIC_API_KEY":"sk-ant-api03-key"})).unwrap();
    assert_eq!(credentials.access_token.expose(), "sk-ant-api03-key");
    assert!(credentials.refresh_token.is_none() && !credentials.needs_refresh());
    assert!(anthropic.import_credentials(json!({"api_key":"sk-ant-oat01-token"})).is_err());
    assert!(OpenAiApi::default().import_credentials(json!({"api_key":"has space"})).is_err());
    let registry = Registry::builtins();
    assert!(registry.get("openai").is_none());
    assert_eq!(registry.get("anthropic-api").unwrap().kind(), proxi::providers::Kind::ApiKey);
}
