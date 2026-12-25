use proxi::accounts::Accounts;
use proxi::auth::{Credentials, Secret, Store};
use proxi::providers::{OpenAiApi, OpenAiOAuth};
use serde_json::Value;

#[test]
fn account_changes_update_settings_and_return_only_display_details() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[routing]\nstrategy = \"balanced\"\n").unwrap();
    let accounts = Accounts::new(Store::new(dir.path().join("auth")), path.clone());
    let provider = OpenAiApi::default();
    let change = accounts.save(&provider, Credentials::api_key("sk-private-test-key").unwrap(), Some("work")).unwrap();
    assert_eq!(change.config.added, ["work"]);
    assert!(change.config.error.is_none());
    assert!(proxi::config::Config::load(&path).unwrap().accounts.contains_key("work"));
    let summary = serde_json::to_value(accounts.list().unwrap()).unwrap();
    assert_eq!(summary[0]["id"], "work");
    let encoded = serde_json::to_string(&change).unwrap();
    assert!(!encoded.contains("sk-private-test-key"));
    assert!(!encoded.contains("access_token"));
    assert!(accounts.save(&provider, Credentials::api_key("sk-private-test-key").unwrap(), Some("copy")).is_err());
    assert_eq!(accounts.list().unwrap().len(), 1);
    let removed = accounts.remove("work").unwrap();
    assert_eq!(removed.removed, ["work"]);
    assert!(proxi::config::Config::load(&path).unwrap().accounts.is_empty());
    assert!(accounts.list().unwrap().is_empty());
}

#[test]
fn an_import_preserves_its_source_and_a_settings_error_does_not_lose_the_account() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("import.json");
    let body = br#"{"api_key":"sk-import-test-key"}"#;
    std::fs::write(&source, body).unwrap();
    // A directory in place of the config produces a portable read failure.
    let config = dir.path().join("config.toml");
    std::fs::create_dir(&config).unwrap();
    let store = Store::new(dir.path().join("auth"));
    let accounts = Accounts::new(store.clone(), config);
    let change = accounts.import(&OpenAiApi::default(), &source, Some("imported")).unwrap();
    assert_eq!(change.account.id, "imported");
    assert!(change.config.error.is_some());
    assert!(store.contains("imported"));
    assert_eq!(std::fs::read(source).unwrap(), body);
    assert!(serde_json::to_value(change).unwrap()["config"]["error"] != Value::Null);
}

#[test]
fn settings_parse_errors_do_not_expose_client_keys_in_ui_results() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let text = "[keys]\nlaptop = \"private-client-key\" invalid\n";
    std::fs::write(&path, text).unwrap();
    let accounts = Accounts::new(Store::new(dir.path().join("auth")), path.clone());
    let change =
        accounts.save(&OpenAiApi::default(), Credentials::api_key("sk-local-test").unwrap(), Some("work")).unwrap();
    let error = change.config.error.as_ref().unwrap();
    assert!(error.contains("invalid TOML") && error.contains("line 2"), "{error}");
    let result = serde_json::to_string(&change).unwrap();
    assert!(!result.contains("private-client-key"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), text);
    assert_eq!(accounts.list().unwrap().len(), 1);
}

#[test]
fn signing_in_under_a_saved_name_renews_that_account_and_no_other() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    let accounts = Accounts::new(store.clone(), dir.path().join("config.toml"));
    let provider = OpenAiOAuth::default();
    let login = |token: &str, account: &str, device: &str| Credentials {
        access_token: Secret::new(token),
        refresh_token: Some(Secret::new(format!("refresh-{token}"))),
        account_id: Some(account.into()),
        device_id: Some(device.into()),
        ..Credentials::default()
    };
    accounts.save(&provider, login("first", "a", "device"), Some("work")).unwrap();
    assert!(accounts.sign_in(&provider, Some("work")).unwrap().is_some());
    accounts.save(&provider, login("second", "a", "new-device"), Some("work")).unwrap();
    let saved = store.read("work").unwrap().credentials;
    assert_eq!(saved.access_token.expose(), "second");
    assert_eq!(saved.device_id.as_deref(), Some("device"));

    let error = accounts.save(&provider, login("third", "b", "device"), Some("work")).unwrap_err().to_string();
    assert!(error.contains("not the account saved as work"), "{error}");
    assert_eq!(store.read("work").unwrap().credentials.access_token.expose(), "second");

    // A saved API key is never replaced, by a sign-in or by another key.
    let key = |key: &str| Credentials::api_key(key).unwrap();
    accounts.save(&OpenAiApi::default(), key("sk-one"), Some("key")).unwrap();
    assert!(accounts.sign_in(&provider, Some("key")).is_err());
    assert!(accounts.save(&provider, login("fourth", "c", "device"), Some("key")).is_err());
    assert!(accounts.save(&OpenAiApi::default(), key("sk-two"), Some("key")).is_err());
    assert_eq!(store.read("key").unwrap().credentials.access_token.expose(), "sk-one");
}
