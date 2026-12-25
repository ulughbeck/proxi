//! `up`'s background work: account and settings reloads, token renewal, and model lists.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::Gateway;
use super::routing::routable;
use crate::auth::Account;
use crate::models::Listed;
use crate::{Error, Result};

/// A file's modification time and size, which change when it is written.
pub(crate) fn file_stamp(path: &std::path::Path) -> Option<(std::time::SystemTime, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

impl Gateway {
    /// Picks up accounts added to or removed from the store, so `up` needs no restart. Loaded accounts keep
    /// their state. Returns the added accounts, whose model lists the upkeep reads.
    pub async fn reload(self: &Arc<Self>) -> Result<Vec<Arc<Account>>> {
        let _reloading = self.reloading.lock().await;
        let loaded = self.accounts().iter().map(|account| account.id.clone()).collect::<std::collections::HashSet<_>>();
        let store = self.store.clone();
        let (names, records) = tokio::task::spawn_blocking(move || {
            let names = store.names()?;
            let records = names
                .iter()
                .filter(|name| !loaded.contains(*name))
                .map(|name| (name.clone(), store.read(name)))
                .collect::<Vec<_>>();
            Ok::<_, Error>((names, records))
        })
        .await
        .map_err(|_| Error::Configuration("account reload task failed".into()))??;
        self.unloadable.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|name| names.contains(name));
        let added = self.open(records);
        let removed = {
            let mut accounts = self.accounts.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            let (kept, removed): (Vec<_>, Vec<_>) = accounts.drain(..).partition(|account| names.contains(&account.id));
            *accounts = kept;
            accounts.extend(added.iter().cloned());
            removed
        };
        if removed.is_empty() && added.is_empty() {
            return Ok(added);
        }
        // A name that returns is a new account. It does not inherit the old one's cooldowns, sessions, or usage.
        // Clear usage first, so an old response holding its lock finishes before routing is cleared too.
        {
            let mut usage = self.usage.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            for id in removed.iter().chain(&added).map(|account| account.id.as_str()) {
                usage.remove(id);
            }
        }
        {
            let mut routing = self.routing();
            for id in removed.iter().chain(&added).map(|account| account.id.as_str()) {
                routing.forget(id);
            }
        }
        {
            let mut listed = self.listed.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            for id in removed.iter().chain(&added).map(|account| account.id.as_str()) {
                listed.remove(id);
            }
        }
        for account in &removed {
            tracing::info!(account = %account.id, "account removed");
        }
        for account in &added {
            tracing::info!(account = %account.id, provider = account.provider.id(), "account added");
        }
        // Both files wait on the disk, so they are written off the async threads.
        let gateway = self.clone();
        tokio::task::spawn_blocking(move || {
            gateway.sync_config_accounts();
            gateway.write_models();
        })
        .await
        .map_err(|_| Error::Configuration("account reload task failed".into()))?;
        if !added.is_empty() {
            self.models_due.notify_one();
        }
        Ok(added)
    }

    /// Reads each account's model list from its upstream, where the provider has one, and updates the cache file. A
    /// failed read keeps the previous list. Returns the accounts whose lists could not be read.
    pub async fn refresh_models(self: &Arc<Self>) -> Vec<(String, Error)> {
        let failures = self.read_models(&self.accounts()).await;
        self.save_models().await;
        failures
    }

    /// Like [`Self::refresh_models`], for accounts whose list is missing, older than `age`, or read under another
    /// client version.
    pub async fn refresh_stale_models(self: &Arc<Self>, age: Duration) -> Vec<(String, Error)> {
        let due = {
            let listed = self.listed.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            let oldest = chrono::Utc::now() - chrono::Duration::from_std(age).unwrap_or(chrono::Duration::MAX);
            self.accounts()
                .into_iter()
                .filter(|account| {
                    listed.get(&account.id).is_none_or(|list| {
                        list.read < oldest || list.client_version != account.provider.client_version()
                    })
                })
                .collect::<Vec<_>>()
        };
        if due.is_empty() {
            return Vec::new();
        }
        let failures = self.read_models(&due).await;
        self.save_models().await;
        failures
    }

    /// Reads the settings file again when it changed. Settings that requests read apply at once: routing, banked
    /// resets, accounts, client keys, and trusted proxies. A file that does not load keeps the previous settings.
    pub fn reload_config(&self) {
        let _guard = self.admin.config_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.reload_config_locked();
    }

    fn reload_config_locked(&self) {
        let Some(path) = &self.settings.config_path else { return };
        let stamp = file_stamp(path);
        {
            let mut seen = self.config_seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if *seen == stamp {
                return;
            }
            *seen = stamp;
        }
        match crate::config::Config::load(path) {
            Ok(config) => {
                self.install_config(config);
                tracing::info!("settings reloaded from {}", path.display());
            }
            Err(error) => tracing::warn!("keeping the previous settings: {error}"),
        }
    }

    /// Applies an already-validated configuration written by the dashboard and records its file stamp, so same-length
    /// edits within one filesystem mtime tick still take effect immediately. Callers must hold `admin.config_lock`.
    pub(crate) fn apply_config(&self, config: crate::config::Config, stamp: Option<(std::time::SystemTime, u64)>) {
        *self.config_seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = stamp;
        self.install_config(config);
    }

    fn install_config(&self, config: crate::config::Config) {
        let previous = self.config();
        // These are set up once when `up` starts.
        if previous.server != config.server {
            tracing::warn!("restart `proxi up` to apply changes to [server]");
        }
        // Trusted proxies apply at once; the rest of [observability] is set up when `up` starts.
        let observability = |config: &crate::config::Config| crate::config::Observability {
            trusted_proxies: Vec::new(),
            ..config.observability.clone()
        };
        if observability(&previous) != observability(&config) {
            tracing::warn!("restart `proxi up` to apply changes to [observability]");
        }
        *self.config.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(config);
    }

    /// Gives each saved account a section in the settings file, and removes the sections of removed accounts.
    fn sync_config_accounts(&self) {
        let Some(path) = &self.settings.config_path else { return };
        let _guard = self.admin.config_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = self.store.names().and_then(|names| crate::config::Config::sync_accounts(path, &names));
        match result {
            Ok((added, removed)) if !added.is_empty() || !removed.is_empty() => self.reload_config_locked(),
            Ok(_) => {}
            Err(error) => tracing::warn!("could not update the accounts in {}: {error}", path.display()),
        }
    }

    /// Writes the current lists to the cache file off the async threads.
    async fn save_models(self: &Arc<Self>) {
        if self.settings.models.is_none() {
            return;
        }
        let gateway = self.clone();
        if tokio::task::spawn_blocking(move || gateway.write_models()).await.is_err() {
            tracing::warn!("could not write the model cache");
        }
    }

    /// Writes the current lists to the cache file. Lists of removed accounts, and models only they listed, are
    /// dropped.
    fn write_models(&self) {
        let Some(path) = &self.settings.models else { return };
        let _saving = self.saving.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let listed = self.listed.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if let Err(error) = crate::models::save(path, &listed) {
            tracing::warn!("could not write the model cache {}: {error}", path.display());
        }
    }

    async fn read_models(&self, accounts: &[Arc<Account>]) -> Vec<(String, Error)> {
        let reads = accounts.iter().map(|account| async move {
            let client = self.clients.get(account.provider.http_profile());
            let result = async {
                let credentials = account.credentials(client, None).await?;
                account.provider.list_models(client, &credentials).await
            }
            .await;
            (account, result)
        });
        let mut failures = Vec::new();
        for (account, result) in futures_util::future::join_all(reads).await {
            let (id, provider) = (account.id.clone(), account.provider.id());
            // An account removed meanwhile, or replaced by a new one under its name, does not get the old list.
            // Reference: CLIProxyAPI f75ea073.
            if !self.loaded(account) {
                continue;
            }
            match result {
                Ok(Some(mut models)) => {
                    let mut variants = std::collections::BTreeMap::new();
                    for model in &mut models {
                        if let Some(Value::Array(members)) = model.as_object_mut().and_then(|m| m.remove("variants"))
                            && let Some(id) = model["id"].as_str()
                        {
                            variants.insert(
                                id.to_owned(),
                                members.iter().filter_map(|m| m.as_str().map(String::from)).collect(),
                            );
                        }
                    }
                    crate::models::learn(&models);
                    let mut ids =
                        models.iter().filter_map(|model| model["id"].as_str().map(String::from)).collect::<Vec<_>>();
                    ids.sort();
                    ids.dedup();
                    let list = Listed {
                        provider: provider.into(),
                        read: chrono::Utc::now(),
                        client_version: account.provider.client_version(),
                        ids,
                        variants,
                    };
                    self.listed.write().unwrap_or_else(std::sync::PoisonError::into_inner).insert(id, list);
                }
                Ok(None) => {}
                Err(error) => failures.push((id, error)),
            }
        }
        failures
    }

    /// Models the accounts routing may use can serve, from their upstream lists, each described once.
    pub(super) fn available_models(&self) -> Vec<Value> {
        let config = self.config();
        let listed = self.listed.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut models = std::collections::BTreeMap::<&str, Value>::new();
        let accounts = self.accounts();
        for list in
            accounts.iter().filter(|account| routable(&config, account)).filter_map(|account| listed.get(&account.id))
        {
            for id in &list.ids {
                models.entry(id).or_insert_with(|| {
                    crate::models::get(id).unwrap_or_else(|| json!({ "id": id, "object": "model" }))
                });
            }
        }
        models.into_values().collect()
    }

    /// Refreshes tokens that expire within their provider's lead, so requests rarely wait for a refresh. A failure
    /// leaves the current token in use and is tried again in five minutes. An account whose credentials failed reads
    /// them again, so signing in again in its linked client brings it back.
    pub async fn renew_tokens(&self) {
        let now = Instant::now();
        let config = self.config();
        let accounts = self.accounts();
        let failed = {
            let routing = self.routing();
            accounts
                .iter()
                .filter(|account| {
                    !config.account(&account.id).disabled && (routing.credentials_failed(account) || account.is_spent())
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        for account in failed {
            if let Err(error) = account.sync().await {
                tracing::debug!(account = %account.id, "could not read the credentials again: {error}");
            }
        }
        let due = {
            let routing = self.routing();
            accounts
                .into_iter()
                .filter(|account| !config.account(&account.id).disabled)
                .filter_map(|account| Some((account.provider.refresh_lead()?, account)))
                .filter(|(lead, account)| {
                    account.needs_renewal(*lead) && routing.renewals.get(&account.id).is_none_or(|retry| *retry <= now)
                })
                .collect::<Vec<_>>()
        };
        // Request-triggered refreshes skip this check: a request in flight proves the machine is awake.
        if !due.is_empty() && !interactive_wake().await {
            tracing::debug!("token renewal deferred until the Mac wakes fully");
            return;
        }
        let renewals = due.iter().map(|(lead, account)| async move {
            let client = self.clients.get(account.provider.http_profile());
            if account.renew(client, *lead).await.is_err() && self.loaded(account) {
                self.routing().renewals.insert(account.id.clone(), Instant::now() + Duration::from_secs(5 * 60));
            }
        });
        futures_util::future::join_all(renewals).await;
    }

    /// Runs `up`'s upkeep: account and settings reloads every two seconds, token renewal and expiring banked resets
    /// every minute, usage readings every ten minutes, and model lists every hour, since accounts gain and lose models
    /// over time. Each job runs on its own task, so a slow upstream delays only its own job, and never overlaps
    /// itself.
    pub fn start_upkeep(self: &Arc<Self>) -> crate::runtime::Background {
        let mut background = crate::runtime::Background::new();
        self.first_readings(&mut background);
        self.every(&mut background, Duration::from_secs(2), true, |gateway| async move {
            if let Err(error) = gateway.reload().await {
                tracing::warn!("could not reload accounts: {error}");
            }
            // Reading the settings file waits on the disk.
            let _ = tokio::task::spawn_blocking(move || gateway.reload_config()).await;
        });
        self.every(
            &mut background,
            Duration::from_secs(60),
            true,
            |gateway| async move { gateway.renew_tokens().await },
        );
        // The first readings run once at startup, so these first run one period later.
        self.every(&mut background, Duration::from_secs(600), false, |gateway| async move {
            gateway.read_usage(Duration::from_secs(540)).await;
        });
        // Banked resets are checked against the wall clock on the readings already taken, so this costs nothing
        // until one is about to expire, and a tick missed while the Mac slept runs as soon as it wakes.
        self.every(&mut background, Duration::from_secs(60), false, |gateway| async move {
            gateway.tend_resets().await;
        });
        let gateway = Arc::downgrade(self);
        let added = self.models_due.clone();
        let mut stopped = background.stopped();
        background.spawn(async move {
            let mut hourly = tokio::time::interval(Duration::from_secs(3600));
            hourly.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            hourly.tick().await;
            loop {
                // New accounts get their lists at once; every list is read again each hour.
                let all = tokio::select! {
                    biased;
                    _ = stopped.changed() => return,
                    _ = hourly.tick() => true,
                    _ = added.notified() => false,
                };
                let Some(gateway) = gateway.upgrade() else { return };
                let failures = if all {
                    gateway.refresh_models().await
                } else {
                    gateway.refresh_stale_models(Duration::from_secs(3600)).await
                };
                for (account, error) in failures {
                    tracing::warn!(account, "could not read the model list: {error}");
                }
            }
        });
        background
    }

    /// Reads model lists, usage, and banked resets once, in that order, without holding up the listener. Requests
    /// that arrive first route on the cached model lists and on accounts with no usage reading. Shutdown stops it.
    fn first_readings(self: &Arc<Self>, background: &mut crate::runtime::Background) {
        let gateway = Arc::downgrade(self);
        let mut stopped = background.stopped();
        background.spawn(async move {
            let Some(gateway) = gateway.upgrade() else { return };
            let readings = async {
                for (account, error) in gateway.refresh_stale_models(Duration::from_secs(3600)).await {
                    tracing::warn!(account, "could not read the model list: {error}");
                }
                gateway.read_usage(Duration::ZERO).await;
                gateway.tend_resets().await;
            };
            tokio::select! {
                biased;
                _ = stopped.changed() => {}
                _ = readings => {}
            }
        });
    }

    /// Runs `job` every `period` on its own task until the gateway is dropped, first at once when `now` is set. A run
    /// that overruns its period delays the next one.
    fn every<F, Job>(self: &Arc<Self>, background: &mut crate::runtime::Background, period: Duration, now: bool, job: F)
    where
        F: Fn(Arc<Self>) -> Job + Send + 'static,
        Job: std::future::Future<Output = ()> + Send + 'static,
    {
        let gateway = Arc::downgrade(self);
        let mut stopped = background.stopped();
        background.spawn(async move {
            let mut interval = tokio::time::interval(period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            if !now {
                interval.tick().await;
            }
            loop {
                tokio::select! {
                    biased;
                    _ = stopped.changed() => return,
                    _ = interval.tick() => {}
                }
                let Some(gateway) = gateway.upgrade() else { return };
                job(gateway).await;
            }
        });
    }
}

/// Whether a background refresh may run now. During a macOS Power Nap or DarkWake the network can drop mid
/// exchange, which leaves the refresh outcome unknown and forces a new sign-in, so the refresh waits for the next
/// tick. Other platforms are always ready.
///
/// This gates every provider, a deliberate deviation from CLIProxyAPI, which gates only Codex.
/// Reference: CLIProxyAPI codexRefreshReadiness, commits 8c6d8b18 and 1f5bf2a5.
async fn interactive_wake() -> bool {
    #[cfg(target_os = "macos")]
    {
        let output =
            tokio::process::Command::new("/usr/bin/pmset").args(["-g", "systemstate"]).kill_on_drop(true).output();
        // An unreadable power state counts as not ready, as in CLIProxyAPI.
        match tokio::time::timeout(Duration::from_secs(2), output).await {
            Ok(Ok(output)) if output.status.success() => fully_awake(&String::from_utf8_lossy(&output.stdout)),
            _ => false,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Reads `pmset -g systemstate` output. Only a full wake has both the Graphics and Network capabilities; a
/// missing line means unexpected output, which also defers.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn fully_awake(systemstate: &str) -> bool {
    let Some(capabilities) =
        systemstate.lines().find_map(|line| line.trim().strip_prefix("Current System Capabilities are:"))
    else {
        return false;
    };
    ["Graphics", "Network"].iter().all(|wanted| capabilities.split_whitespace().any(|field| field == *wanted))
}

#[cfg(test)]
mod wake_tests {
    use super::fully_awake;

    #[test]
    fn full_wake_has_graphics_and_network() {
        assert!(fully_awake("System sleep state\nCurrent System Capabilities are: CPU Graphics Audio Network\n"));
    }

    #[test]
    fn dark_wake_defers() {
        assert!(!fully_awake("  Current System Capabilities are: CPU Audio Network\n"));
        assert!(!fully_awake("Current System Capabilities are: CPU Graphics Audio\n"));
    }

    #[test]
    fn unexpected_output_defers() {
        assert!(!fully_awake("something else\n"));
        assert!(!fully_awake(""));
    }
}
