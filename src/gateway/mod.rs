//! Shared request handling. All upstream-specific decisions go through `Provider`.
//!
//! `routing` picks and cools down accounts, `attempt` sends one client request to them in turn, `stream` reads their
//! answers, `http` and `websocket` serve the endpoints, and `upkeep` and `resets` run in the background.

mod attempt;
pub(crate) mod http;
mod resets;
mod routing;
mod stream;
mod upkeep;
mod websocket;

use std::collections::HashMap;
use std::sync::Arc;

use crate::auth::{Account, Store};
use crate::models::Listed;
use crate::observability::LogStore;
use crate::providers::Registry;
use crate::{Error, Result};

pub(crate) use attempt::{codex_client, review_parent, routed, session_identity, upstream_message};
pub(crate) use http::{client_name, still_authorized};
pub(crate) use routing::{Attempt, Busy, Tries};
pub(crate) use upkeep::file_stamp;

/// The most a whole upstream response may hold when proxi reads it, rather than relaying it.
const MAX_RESPONSE: usize = 64 * 1024 * 1024;

/// The most a client request body or WebSocket message may hold.
pub(crate) const MAX_BODY: usize = 32 * 1024 * 1024;

#[derive(Default)]
pub struct Settings {
    /// The settings at startup. `up` then follows changes to `config_path`; read the current ones with
    /// [`Gateway::config`].
    pub config: crate::config::Config,
    /// The settings file, kept in step with the saved accounts and read again when it changes.
    pub config_path: Option<std::path::PathBuf>,
    /// Where model lists are kept between runs. `None` keeps them in memory only.
    pub models: Option<std::path::PathBuf>,
    /// Where the accounts that wrote ChatGPT compactions are kept between runs. `None` keeps them in memory only.
    pub compactions: Option<std::path::PathBuf>,
    /// Where the banked resets proxi asked for lately are kept between runs. `None` keeps them in memory only.
    pub resets: Option<std::path::PathBuf>,
    pub logs: Option<LogStore>,
}

pub struct Gateway {
    pub(crate) admin: crate::management::Admin,
    registry: Registry,
    store: Store,
    /// Replaced as accounts are added to or removed from the store.
    accounts: std::sync::RwLock<Vec<Arc<Account>>>,
    /// Held for a whole reload. The upkeep and the dashboard both reload, and two at once would load a new
    /// account twice.
    reloading: tokio::sync::Mutex<()>,
    /// Account files that could not be loaded, so each is reported once.
    unloadable: std::sync::Mutex<std::collections::HashSet<String>>,
    pub(crate) clients: Arc<crate::transport::Clients>,
    pub(crate) settings: Settings,
    routing: Arc<std::sync::Mutex<routing::Routing>>,
    /// Numbers upstream requests in the order they are sent.
    dispatches: std::sync::atomic::AtomicU64,
    pub(crate) history: crate::history::Shared,
    /// Model lists read from the upstreams, by account ID. Accounts without one use their provider's naming rules.
    listed: std::sync::RwLock<std::collections::BTreeMap<String, Listed>>,
    /// Held while the model cache file is written.
    saving: std::sync::Mutex<()>,
    /// Held while the compaction writers are copied and written to disk.
    saving_compactions: Arc<std::sync::Mutex<()>>,
    /// The latest usage reading for each subscription, by account ID.
    usage: std::sync::RwLock<HashMap<String, crate::usage::Usage>>,
    /// Held while deciding on and spending a banked reset, so concurrent requests do not spend two.
    redeeming: tokio::sync::Mutex<()>,
    /// Wakes the model-list upkeep when accounts are added, so their lists are read without delaying reloads.
    models_due: Arc<tokio::sync::Notify>,
    /// The current settings, replaced when the settings file changes.
    config: std::sync::RwLock<Arc<crate::config::Config>>,
    /// The settings file's modification time and size when it was last read.
    config_seen: std::sync::Mutex<Option<(std::time::SystemTime, u64)>>,
}

/// A standard HTTP client for requests outside account traffic, such as `doctor`'s health check. Redirects cannot
/// forward tokens.
pub fn http_client() -> Result<wreq::Client> {
    crate::transport::client(crate::transport::Profile::Standard)
}

impl Gateway {
    /// Loads every readable account in the store. An unreadable account file is skipped with a warning.
    pub fn load(registry: Registry, store: Store, settings: Settings) -> Result<Arc<Self>> {
        let names = store.names()?;
        let records = names.iter().map(|name| (name.clone(), store.read(name))).collect();
        let (config, config_seen) =
            (settings.config.clone(), settings.config_path.as_deref().and_then(upkeep::file_stamp));
        let gateway = Self {
            admin: crate::management::Admin::default(),
            registry,
            store,
            accounts: std::sync::RwLock::new(Vec::new()),
            unloadable: std::sync::Mutex::new(Default::default()),
            clients: Arc::new(crate::transport::Clients::new()?),
            settings,
            routing: Arc::new(std::sync::Mutex::new(routing::Routing::default())),
            dispatches: std::sync::atomic::AtomicU64::new(0),
            history: Arc::new(std::sync::Mutex::new(crate::history::History::default())),
            listed: std::sync::RwLock::new(Default::default()),
            saving: std::sync::Mutex::new(()),
            saving_compactions: Arc::new(std::sync::Mutex::new(())),
            usage: std::sync::RwLock::new(HashMap::new()),
            redeeming: tokio::sync::Mutex::new(()),
            reloading: tokio::sync::Mutex::new(()),
            models_due: Arc::new(tokio::sync::Notify::new()),
            config: std::sync::RwLock::new(Arc::new(config)),
            config_seen: std::sync::Mutex::new(config_seen),
        };
        let accounts = gateway.open(records);
        if let Some(path) = &gateway.settings.models {
            let mut cached = crate::models::load(path);
            let mut listed = gateway.listed.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            for account in &accounts {
                if let Some(list) = cached.remove(&account.id).filter(|list| list.provider == account.provider.id()) {
                    listed.insert(account.id.clone(), list);
                }
            }
        }
        *gateway.accounts.write().unwrap_or_else(std::sync::PoisonError::into_inner) = accounts;
        gateway.load_compactions();
        gateway.load_claims();
        Ok(Arc::new(gateway))
    }

    /// Builds accounts from store records, reporting each one that cannot be used.
    fn open(&self, records: Vec<(String, Result<crate::auth::AccountRecord>)>) -> Vec<Arc<Account>> {
        let mut unloadable = self.unloadable.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut accounts = Vec::new();
        for (name, record) in records {
            let account = record.and_then(|record| {
                let provider = self
                    .registry
                    .get(&record.provider)
                    .ok_or_else(|| Error::Configuration(format!("unknown provider {}", record.provider)))?;
                Ok(Arc::new(Account::new(record, provider, self.store.clone())))
            });
            match account {
                Ok(account) => {
                    unloadable.remove(&name);
                    accounts.push(account);
                }
                Err(error) => {
                    if unloadable.insert(name.clone()) {
                        tracing::warn!(account = %name, "account not loaded: {error}");
                    }
                }
            }
        }
        accounts
    }

    /// The accounts in use now.
    pub fn accounts(&self) -> Vec<Arc<Account>> {
        self.accounts.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    pub(crate) fn store(&self) -> &Store {
        &self.store
    }

    pub(crate) fn registry(&self) -> &Registry {
        &self.registry
    }

    pub fn account_count(&self) -> usize {
        self.accounts.read().unwrap_or_else(std::sync::PoisonError::into_inner).len()
    }

    fn loaded(&self, account: &Account) -> bool {
        self.accounts
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|loaded| std::ptr::eq(loaded.as_ref(), account))
    }

    /// The current settings.
    pub fn config(&self) -> Arc<crate::config::Config> {
        self.config.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    fn routing(&self) -> std::sync::MutexGuard<'_, routing::Routing> {
        self.routing.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
