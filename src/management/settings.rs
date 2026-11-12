use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::auth::AccountRecord;
use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use toml_edit::{DocumentMut, Item, Table};

use super::{ApiError, ApiResult, JsonBody};
use crate::config::{Config, Strategy};
use crate::gateway::Gateway;
use crate::providers::Kind;
use crate::usage::Usage;

#[derive(Serialize)]
struct ClientKeyName {
    name: String,
}

#[derive(Serialize)]
pub(super) struct ConfigView {
    revision: String,
    server: ServerView,
    clients: ClientsView,
    observability: ObservabilityView,
}

#[derive(Serialize)]
pub(super) struct SavedConfigView {
    #[serde(flatten)]
    view: ConfigView,
    restart_required: Vec<&'static str>,
}

#[derive(Serialize)]
struct ServerView {
    listen: String,
    log: String,
}
#[derive(Serialize)]
struct ClientsView {
    keys: Vec<ClientKeyName>,
}
#[derive(Serialize)]
struct ObservabilityView {
    capture_content: bool,
    retention_days: u32,
    max_requests: u32,
    trusted_proxies: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct ConfigWrite {
    revision: String,
    server: ServerInput,
    clients: ClientsInput,
    observability: ObservabilityInput,
}
#[derive(Deserialize)]
struct ServerInput {
    listen: String,
    log: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClientsInput {
    keys: Vec<ClientKeyInput>,
}
#[derive(Deserialize)]
struct ClientKeyInput {
    name: String,
    #[serde(default)]
    key: Option<String>,
}
#[derive(Deserialize)]
struct ObservabilityInput {
    capture_content: bool,
    retention_days: u32,
    max_requests: u32,
    trusted_proxies: Vec<String>,
}

#[derive(Serialize)]
pub(super) struct QuotaView {
    revision: String,
    routing: RoutingView,
    banked_resets: BankedResetsView,
    accounts: Vec<QuotaAccountView>,
}
#[derive(Serialize)]
struct RoutingView {
    strategy: String,
    avoid_above: f64,
    weekly_pacing: bool,
    extra_usage: String,
    api_keys: String,
    max_attempts: usize,
}
#[derive(Serialize)]
struct BankedResetsView {
    redeem: String,
    redeem_if_reset_farther_than: String,
    before_expiry_above: f64,
    remind: bool,
}
#[derive(Serialize)]
struct QuotaAccountView {
    id: String,
    provider: String,
    email: Option<String>,
    weight: f64,
    order: Option<i64>,
    disabled: bool,
    usage: Option<UsageView>,
}
#[derive(Serialize)]
struct UsageView {
    polled: Option<DateTime<Utc>>,
    observed: Option<DateTime<Utc>>,
    windows: Vec<WindowView>,
    banked_resets: usize,
    reset_expires_at: Option<DateTime<Utc>>,
}
#[derive(Serialize)]
struct WindowView {
    label: String,
    remaining_percent: f64,
    used: f64,
    length_seconds: u64,
    resets_at: DateTime<Utc>,
}

#[derive(Deserialize)]
pub(super) struct QuotaWrite {
    revision: String,
    routing: RoutingInput,
    banked_resets: BankedResetsInput,
    accounts: Vec<AccountConfigInput>,
}
#[derive(Deserialize)]
struct RoutingInput {
    strategy: String,
    avoid_above: f64,
    weekly_pacing: bool,
    extra_usage: String,
    api_keys: String,
    max_attempts: usize,
}
#[derive(Deserialize)]
struct BankedResetsInput {
    redeem: String,
    redeem_if_reset_farther_than: String,
    before_expiry_above: f64,
    remind: bool,
}
#[derive(Deserialize)]
struct AccountConfigInput {
    id: String,
    weight: f64,
    order: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AccountWrite {
    disabled: bool,
}

pub(super) async fn save_account(
    State(gateway): State<Arc<Gateway>>,
    AxumPath(id): AxumPath<String>,
    JsonBody(input): JsonBody<AccountWrite>,
) -> ApiResult<Json<serde_json::Value>> {
    let path = config_path(&gateway)?;
    let writer = gateway.clone();
    let (id, previous_revision, revision) = tokio::task::spawn_blocking(move || {
        let _guard = writer.admin.config_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !writer.store().names().map_err(|_| unavailable("could not read saved accounts"))?.contains(&id) {
            return Err(ApiError(StatusCode::NOT_FOUND, "Account not found".into()));
        }
        let (previous_revision, _) = read_config(&path)?;
        let mut document = read_document(&path)?;
        let accounts = table(&mut document, "accounts")?;
        let account = accounts.entry(&id).or_insert_with(|| Item::Table(Table::new()));
        let account = account.as_table_mut().ok_or_else(|| invalid("account settings must be tables"))?;
        set(account, "disabled", input.disabled);
        let text = document.to_string();
        Config::parse(&text).map_err(|_| invalid("account settings are invalid"))?;
        atomic_write(&path, text.as_bytes())?;
        Ok((id, previous_revision, revision_for(text.as_bytes())))
    })
    .await??;
    tokio::task::spawn_blocking(move || gateway.reload_config()).await?;
    Ok(Json(serde_json::json!({
        "id": id,
        "disabled": input.disabled,
        "previous_revision": previous_revision,
        "revision": revision,
    })))
}

pub(super) async fn config(State(gateway): State<Arc<Gateway>>) -> ApiResult<Json<ConfigView>> {
    let path = config_path(&gateway)?;
    let (revision, config) = tokio::task::spawn_blocking(move || read_config(&path)).await??;
    Ok(Json(config_view(revision, &config)))
}

pub(super) async fn save_config(
    State(gateway): State<Arc<Gateway>>,
    JsonBody(input): JsonBody<ConfigWrite>,
) -> ApiResult<Json<SavedConfigView>> {
    let path = config_path(&gateway)?;
    let writer = Arc::clone(&gateway);
    let result = tokio::task::spawn_blocking(move || {
        let _guard = writer.admin.config_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (revision, current) = read_config(&path)?;
        check_revision(&input.revision, &revision)?;
        let document = read_document(&path)?;
        let mut document = document;
        update_config(&mut document, &input, &current)?;
        let text = document.to_string();
        let parsed = Config::parse(&text).map_err(|_| invalid("configuration values are invalid"))?;
        atomic_write(&path, text.as_bytes())?;
        let revision = revision_for(text.as_bytes());
        let mut restart_required = Vec::new();
        if current.server != parsed.server {
            restart_required.push("server");
        }
        let startup_observability = |config: &Config| {
            let mut observability = config.observability.clone();
            observability.trusted_proxies.clear();
            observability
        };
        if startup_observability(&current) != startup_observability(&parsed) {
            restart_required.push("observability");
        }
        Ok::<_, ApiError>((revision, parsed, restart_required))
    })
    .await??;
    let reloader = Arc::clone(&gateway);
    tokio::task::spawn_blocking(move || reloader.reload_config()).await?;
    Ok(Json(SavedConfigView { view: config_view(result.0, &result.1), restart_required: result.2 }))
}

pub(super) async fn quota(State(gateway): State<Arc<Gateway>>) -> ApiResult<Json<QuotaView>> {
    let path = config_path(&gateway)?;
    let reader = Arc::clone(&gateway);
    let (revision, config, records) = tokio::task::spawn_blocking(move || {
        let (revision, config) = read_config(&path)?;
        let records = reader.store().list().map_err(|_| unavailable("could not read saved accounts"))?;
        Ok::<_, ApiError>((revision, config, records))
    })
    .await??;
    Ok(Json(quota_view(&gateway, revision, config, records)))
}

pub(super) async fn save_quota(
    State(gateway): State<Arc<Gateway>>,
    JsonBody(input): JsonBody<QuotaWrite>,
) -> ApiResult<Json<QuotaView>> {
    let path = config_path(&gateway)?;
    let writer = Arc::clone(&gateway);
    let (revision, config, records) = tokio::task::spawn_blocking(move || {
        let _guard = writer.admin.config_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (revision, _) = read_config(&path)?;
        check_revision(&input.revision, &revision)?;
        let mut document = read_document(&path)?;
        update_quota(&mut document, &input, &writer)?;
        let text = document.to_string();
        let parsed = Config::parse(&text).map_err(|_| invalid("quota settings are invalid"))?;
        let records = writer.store().list().map_err(|_| unavailable("could not read saved accounts"))?;
        atomic_write(&path, text.as_bytes())?;
        Ok::<_, ApiError>((revision_for(text.as_bytes()), parsed, records))
    })
    .await
    .map_err(ApiError::from)??;
    let reloader = Arc::clone(&gateway);
    tokio::task::spawn_blocking(move || reloader.reload_config()).await?;
    Ok(Json(quota_view(&gateway, revision, config, records)))
}

pub(super) async fn refresh_quota(State(gateway): State<Arc<Gateway>>) -> ApiResult<Json<QuotaView>> {
    gateway.read_usage(Duration::ZERO).await;
    quota(State(gateway)).await
}

fn config_path(gateway: &Gateway) -> ApiResult<PathBuf> {
    gateway
        .settings
        .config_path
        .clone()
        .ok_or_else(|| ApiError(StatusCode::SERVICE_UNAVAILABLE, "configuration file is unavailable".into()))
}

fn read_config(path: &Path) -> ApiResult<(String, Config)> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return Err(unavailable("could not read configuration file")),
    };
    let config = if bytes.is_empty() {
        Config::default()
    } else {
        let text = std::str::from_utf8(&bytes).map_err(|_| invalid("configuration file is not UTF-8"))?;
        Config::parse(text).map_err(|_| invalid("configuration file is invalid"))?
    };
    Ok((revision_for(&bytes), config))
}

fn read_document(path: &Path) -> ApiResult<DocumentMut> {
    match std::fs::read_to_string(path) {
        Ok(text) => text.parse().map_err(|_| invalid("configuration file has invalid TOML")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(DocumentMut::new()),
        Err(_) => Err(unavailable("could not read configuration file")),
    }
}

fn revision_for(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"proxi-config-v1\0");
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn check_revision(expected: &str, actual: &str) -> ApiResult<()> {
    if expected != actual {
        return Err(ApiError(StatusCode::CONFLICT, "configuration changed; reload before saving".into()));
    }
    Ok(())
}

fn config_view(revision: String, config: &Config) -> ConfigView {
    ConfigView {
        revision,
        server: ServerView { listen: config.server.listen.to_string(), log: config.server.log.clone() },
        clients: ClientsView {
            keys: config.clients.keys.keys().map(|name| ClientKeyName { name: name.clone() }).collect(),
        },
        observability: ObservabilityView {
            capture_content: config.observability.capture_content,
            retention_days: config.observability.retention_days,
            max_requests: config.observability.max_requests,
            trusted_proxies: config.observability.trusted_proxies.iter().map(ToString::to_string).collect(),
        },
    }
}

fn quota_view(gateway: &Gateway, revision: String, config: Config, records: Vec<AccountRecord>) -> QuotaView {
    let mut accounts = Vec::new();
    for record in records {
        if !is_subscription(gateway, &record.provider) {
            continue;
        }
        let settings = config.account(&record.id);
        let usage = gateway.usage(&record.id).map(usage_view);
        accounts.push(QuotaAccountView {
            id: record.id,
            provider: record.provider,
            email: record.credentials.email,
            weight: settings.weight,
            order: settings.order,
            disabled: settings.disabled,
            usage,
        });
    }
    accounts.sort_by(|a, b| a.id.cmp(&b.id));
    let routing = config.routing;
    let banked = config.banked_resets;
    QuotaView {
        revision,
        routing: RoutingView {
            strategy: strategy_name(routing.strategy).into(),
            avoid_above: routing.avoid_above,
            weekly_pacing: routing.weekly_pacing,
            extra_usage: match routing.extra_usage {
                crate::config::ExtraUsage::Never => "never",
                crate::config::ExtraUsage::Fallback => "fallback",
            }
            .into(),
            api_keys: match routing.api_keys {
                crate::config::ApiKeys::Fallback => "fallback",
                crate::config::ApiKeys::Off => "off",
            }
            .into(),
            max_attempts: routing.max_attempts,
        },
        banked_resets: BankedResetsView {
            redeem: match banked.redeem {
                crate::config::Redeem::Off => "off",
                crate::config::Redeem::WhenExhausted => "when-exhausted",
            }
            .into(),
            redeem_if_reset_farther_than: duration_text(banked.redeem_if_reset_farther_than),
            before_expiry_above: banked.before_expiry_above,
            remind: banked.remind,
        },
        accounts,
    }
}

fn usage_view(usage: Usage) -> UsageView {
    let mut windows = usage.current(Utc::now()).collect::<Vec<_>>();
    windows.sort_by_key(|window| window.length);
    UsageView {
        polled: usage.polled,
        observed: usage.observed,
        windows: windows
            .into_iter()
            .map(|window| WindowView {
                label: window.label(),
                remaining_percent: window.remaining_percent(),
                used: window.used,
                length_seconds: window.length.as_secs(),
                resets_at: window.resets_at,
            })
            .collect(),
        banked_resets: usage.resets.len(),
        reset_expires_at: usage.resets.iter().filter_map(|reset| reset.expires_at).min(),
    }
}

fn update_config(document: &mut DocumentMut, input: &ConfigWrite, current: &Config) -> ApiResult<()> {
    let server = table(document, "server")?;
    set(server, "listen", &input.server.listen);
    set(server, "log", &input.server.log);
    let clients = table(document, "clients")?;
    let mut names = HashSet::new();
    for item in &input.clients.keys {
        if !names.insert(item.name.as_str()) {
            return Err(invalid("client key names must be unique"));
        }
        let key = item
            .key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .or_else(|| current.clients.keys.get(&item.name).map(|key| key.expose()))
            .ok_or_else(|| invalid("enter a key for each new client name"))?;
        let key_table = match clients.get_mut("keys") {
            Some(item) => item.as_table_mut().ok_or_else(|| invalid("clients.keys must be a table"))?,
            None => {
                clients["keys"] = Item::Table(Table::new());
                clients["keys"].as_table_mut().expect("inserted as a table")
            }
        };
        set(key_table, &item.name, key);
    }
    if let Some(key_table) = clients.get_mut("keys").and_then(Item::as_table_mut) {
        let removed = key_table
            .iter()
            .map(|(name, _)| name.to_owned())
            .filter(|name| !names.contains(name.as_str()))
            .collect::<Vec<_>>();
        for name in removed {
            key_table.remove(&name);
        }
        if key_table.is_empty() {
            clients.remove("keys");
        }
    }
    let observability = table(document, "observability")?;
    set(observability, "capture-content", input.observability.capture_content);
    set(observability, "retention-days", i64::from(input.observability.retention_days));
    set(observability, "max-requests", i64::from(input.observability.max_requests));
    let proxies = input
        .observability
        .trusted_proxies
        .iter()
        .map(|proxy| toml_edit::Value::from(proxy.as_str()))
        .collect::<toml_edit::Array>();
    set(observability, "trusted-proxies", proxies);
    Ok(())
}

fn update_quota(document: &mut DocumentMut, input: &QuotaWrite, gateway: &Gateway) -> ApiResult<()> {
    let ids = gateway
        .store()
        .list()
        .map_err(|_| unavailable("could not read saved accounts"))?
        .into_iter()
        .filter(|record| is_subscription(gateway, &record.provider))
        .map(|record| record.id)
        .collect::<HashSet<_>>();
    apply_quota(document, input, &ids)
}

fn is_subscription(gateway: &Gateway, provider: &str) -> bool {
    gateway.registry().get(provider).is_some_and(|provider| provider.kind() == Kind::Subscription)
}

fn apply_quota(document: &mut DocumentMut, input: &QuotaWrite, ids: &HashSet<String>) -> ApiResult<()> {
    let routing = table(document, "routing")?;
    let strategy = match input.routing.strategy.as_str() {
        "use-expiring" | "balanced" | "fill-first" | "round-robin" => input.routing.strategy.as_str(),
        _ => return Err(invalid("routing.strategy must be use-expiring, balanced, fill-first, or round-robin")),
    };
    set(routing, "strategy", strategy);
    set(routing, "avoid-above", input.routing.avoid_above);
    set(routing, "weekly-pacing", input.routing.weekly_pacing);
    set(routing, "extra-usage", enum_value(&input.routing.extra_usage, &["never", "fallback"], "routing.extra_usage")?);
    set(routing, "api-keys", enum_value(&input.routing.api_keys, &["fallback", "off"], "routing.api_keys")?);
    set(
        routing,
        "max-attempts",
        i64::try_from(input.routing.max_attempts).map_err(|_| invalid("routing.max_attempts is too large"))?,
    );
    let banked = table(document, "banked-resets")?;
    set(banked, "redeem", enum_value(&input.banked_resets.redeem, &["off", "when-exhausted"], "banked_resets.redeem")?);
    set(banked, "redeem-if-reset-farther-than", input.banked_resets.redeem_if_reset_farther_than.trim());
    set(banked, "before-expiry-above", input.banked_resets.before_expiry_above);
    set(banked, "remind", input.banked_resets.remind);
    let mut changed = HashSet::new();
    for account in &input.accounts {
        if !ids.contains(&account.id) {
            return Err(invalid("account list includes an account that is not saved"));
        }
        if !changed.insert(&account.id) {
            return Err(invalid("account settings must be unique"));
        }
        let accounts = table(document, "accounts")?;
        let item = accounts.entry(&account.id).or_insert_with(|| Item::Table(Table::new()));
        let account_table = item.as_table_mut().ok_or_else(|| invalid("account settings must be tables"))?;
        set(account_table, "weight", account.weight);
        if let Some(order) = account.order {
            set(account_table, "order", order);
        } else {
            account_table.remove("order");
        }
    }
    if changed.len() != ids.len() {
        return Err(invalid("include every saved subscription account"));
    }
    Ok(())
}

/// Writes a value and keeps the spacing and comment around the one it replaces.
fn set(table: &mut Table, key: &str, new: impl Into<toml_edit::Value>) {
    let mut new = new.into();
    if let Some(old) = table.get(key).and_then(Item::as_value) {
        *new.decor_mut() = old.decor().clone();
    }
    table[key] = Item::Value(new);
}

fn table<'a>(document: &'a mut DocumentMut, name: &str) -> ApiResult<&'a mut Table> {
    let item = document.entry(name).or_insert_with(|| Item::Table(Table::new()));
    item.as_table_mut().ok_or_else(|| invalid("configuration section must be a table"))
}

fn enum_value<'a>(actual: &'a str, values: &[&'a str], field: &str) -> ApiResult<&'a str> {
    values
        .iter()
        .copied()
        .find(|value| *value == actual)
        .ok_or_else(|| invalid(&format!("{field} has an unsupported value")))
}

fn strategy_name(strategy: Strategy) -> &'static str {
    match strategy {
        Strategy::UseExpiring => "use-expiring",
        Strategy::Balanced => "balanced",
        Strategy::FillFirst => "fill-first",
        Strategy::RoundRobin => "round-robin",
    }
}

fn duration_text(duration: Duration) -> String {
    let seconds = duration.as_secs();
    for (suffix, unit) in [("d", 86_400), ("h", 3_600), ("m", 60), ("s", 1)] {
        if seconds.is_multiple_of(unit) {
            return format!("{}{suffix}", seconds / unit);
        }
    }
    format!("{seconds}s")
}

fn atomic_write(path: &Path, bytes: &[u8]) -> ApiResult<()> {
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|_| unavailable("could not create configuration directory"))?;
    let mut temp =
        tempfile::NamedTempFile::new_in(dir).map_err(|_| unavailable("could not write configuration file"))?;
    if let Ok(metadata) = std::fs::metadata(path) {
        temp.as_file()
            .set_permissions(metadata.permissions())
            .map_err(|_| unavailable("could not preserve configuration permissions"))?;
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            temp.as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|_| unavailable("could not secure configuration file"))?;
        }
    }
    std::io::Write::write_all(&mut temp, bytes).map_err(|_| unavailable("could not write configuration file"))?;
    temp.persist(path).map_err(|_| unavailable("could not replace configuration file"))?;
    Ok(())
}

fn invalid(message: &str) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, message.into())
}
fn unavailable(message: &str) -> ApiError {
    ApiError(StatusCode::SERVICE_UNAVAILABLE, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revisions_compare_file_bytes_and_reject_stale_writes() {
        let first = revision_for(b"[routing]\nstrategy='balanced'\n");
        let second = revision_for(b"[routing]\nstrategy='fill-first'\n");
        assert_ne!(first, second);
        assert!(check_revision(&first, &first).is_ok());
        assert_eq!(check_revision(&first, &second).unwrap_err().0, StatusCode::CONFLICT);
    }

    #[test]
    fn blank_client_key_keeps_the_secret_and_views_only_names() {
        let source = "[clients]\ncodex-version = '1.2.3'\nclaude-code-version = '4.5.6'\n[clients.keys]\nlaptop = 'secret-value'\n";
        let current = Config::parse(source).unwrap();
        let mut document = source.parse::<DocumentMut>().unwrap();
        let input = ConfigWrite {
            revision: revision_for(source.as_bytes()),
            server: ServerInput { listen: "127.0.0.1:7769".into(), log: "info".into() },
            clients: ClientsInput { keys: vec![ClientKeyInput { name: "laptop".into(), key: Some("  ".into()) }] },
            observability: ObservabilityInput {
                capture_content: false,
                retention_days: 30,
                max_requests: 100,
                trusted_proxies: vec![],
            },
        };
        update_config(&mut document, &input, &current).unwrap();
        let saved = document.to_string();
        assert!(saved.contains("laptop = \"secret-value\""));
        assert!(saved.contains("codex-version = '1.2.3'"));
        assert!(saved.contains("claude-code-version = '4.5.6'"));
        let view = serde_json::to_string(&config_view(revision_for(saved.as_bytes()), &Config::parse(&saved).unwrap()))
            .unwrap();
        assert!(view.contains("laptop"));
        assert!(!view.contains("secret-value"));
        assert!(!view.contains("codex_version"));
        assert!(!view.contains("claude_code_version"));
    }

    #[test]
    fn quota_edit_preserves_other_sections_and_validates_selected_values() {
        let source = "# keep this note\n[clients]\ncodex-version = '1.2.3'\n[clients.keys]\nwork = 'hidden'\n\n[routing]\nstrategy = 'balanced' # how accounts rank\n\n[accounts.one]\nweight = 2\ndisabled = false\n";
        let mut document = source.parse::<DocumentMut>().unwrap();
        let mut input: QuotaWrite = serde_json::from_value(serde_json::json!({
            "revision": revision_for(source.as_bytes()),
            "routing": {"strategy":"fill-first", "avoid_above":0.8, "weekly_pacing":true, "extra_usage":"fallback", "api_keys":"off", "max_attempts":2},
            "banked_resets": {"redeem":"off", "redeem_if_reset_farther_than":"24h", "before_expiry_above":0.7, "remind":true},
            "accounts": [{"id":"one", "weight":4.0, "order":1}]
        })).unwrap();
        input.routing.strategy = "fill-first".into();
        apply_quota(&mut document, &input, &HashSet::from(["one".to_owned()])).unwrap();
        let saved = document.to_string();
        assert!(saved.contains("# keep this note"));
        assert!(saved.contains("strategy = \"fill-first\" # how accounts rank"), "{saved}");
        assert!(saved.contains("work = 'hidden'"));
        assert_eq!(Config::parse(&saved).unwrap().accounts["one"].weight, 4.0);
        assert!(!Config::parse(&saved).unwrap().accounts["one"].disabled);
        assert_eq!(document["routing"]["strategy"].as_str(), Some("fill-first"));
    }
}
