//! Usage readings, and when proxi spends a subscription's banked resets.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::Gateway;
use super::routing::routable;
use crate::auth::Account;
use crate::config::Redeem;
use crate::observability::Trace;
use crate::providers::{Kind, Operation};
use crate::{Error, Result};

/// The least time between readings of one account's usage before spending a banked reset, so requests that arrive
/// while every subscription is used up do not each wait on the usage endpoint.
const RESET_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// Why proxi would spend a banked reset.
#[derive(Clone, Copy)]
enum Spend {
    /// The account's limit is used up, and resets later than the settings allow to wait.
    UsedUp,
    /// A reset expires within a day, and the account is already as full as the settings ask.
    Expiring,
}

impl Spend {
    fn reason(self) -> &'static str {
        match self {
            Self::UsedUp => "its limit is used up",
            Self::Expiring => "it expires within a day",
        }
    }
}

impl Gateway {
    /// Records usage the upstream reported with a response.
    pub(crate) fn observe(&self, account: &Account, reading: Option<crate::usage::Usage>) {
        if let Some(reading) = reading {
            let mut usage = self.usage.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !self.loaded(account) {
                return;
            }
            usage.entry(account.id.clone()).or_default().observe(reading);
            if account.provider.kind() == Kind::Subscription
                && let Some(reading) = usage.get(&account.id)
                && let Some(logs) = self.settings.logs.as_ref()
            {
                logs.quota_sample(&account.id, account.provider.id(), reading);
            }
        }
    }

    /// The latest usage reading for an account.
    pub fn usage(&self, account: &str) -> Option<crate::usage::Usage> {
        self.usage.read().unwrap_or_else(std::sync::PoisonError::into_inner).get(account).cloned()
    }

    /// Reads each subscription's usage endpoint, where its provider has one, when the last read is older than
    /// `stale`. Responses keep the windows current in between; only the endpoint reports banked resets.
    pub async fn read_usage(&self, stale: Duration) {
        let now = chrono::Utc::now();
        let due = self
            .accounts()
            .into_iter()
            .filter(|account| account.provider.kind() == Kind::Subscription)
            .filter(|account| {
                self.usage(&account.id)
                    .and_then(|usage| usage.polled)
                    .is_none_or(|polled| (now - polled).to_std().is_ok_and(|age| age >= stale))
            })
            .collect::<Vec<_>>();
        futures_util::future::join_all(due.iter().map(|account| async move {
            if let Err(error) = self.poll_usage(account).await {
                tracing::debug!(account = %account.id, "could not read usage: {error}");
            }
        }))
        .await;
    }

    /// Reads the account's usage endpoint and keeps the reading. A failed read leaves the previous reading in place
    /// and returns the error, so the old reading is never taken for a new one.
    async fn poll_usage(&self, account: &Account) -> Result<crate::usage::Usage> {
        let _reading = account.reading_usage.lock().await;
        self.fetch_usage(account).await
    }

    /// Hub readers share a five-minute snapshot, including failed reads, instead of polling for every endpoint.
    pub(crate) async fn quota_report(&self, account: &Account) -> Result<crate::usage::QuotaReport> {
        let _reading = account.reading_usage.lock().await;
        if !self.loaded(account) {
            return Err(Error::InvalidRequest("account is no longer loaded".into()));
        }
        let reading = match self.usage(&account.id) {
            Some(reading)
                if reading.polled.is_some_and(|polled| {
                    (chrono::Utc::now() - polled).to_std().is_ok_and(|age| age < Duration::from_secs(300))
                }) =>
            {
                reading
            }
            _ => self.fetch_usage(account).await?,
        };
        reading.report.ok_or_else(|| Error::Upstream {
            status: 503,
            message: "account quota is unavailable".into(),
            retry_after: None,
        })
    }

    async fn fetch_usage(&self, account: &Account) -> Result<crate::usage::Usage> {
        // Reference: Management Center fetchClaudeQuota at 64b4f5ae drops Retry-After; this wait is proxi's.
        // Every caller holds reading_usage, so a queued refresh must also respect the previous response's wait.
        if let Some(wait) = self.usage(&account.id).and_then(|usage| usage.poll_retry_after(chrono::Utc::now())) {
            return Err(Error::Upstream {
                status: 503,
                message: "usage checks deferred by the upstream".into(),
                retry_after: Some(wait),
            });
        }
        let client = self.clients.get(account.provider.http_profile());
        let result = match account.credentials(client, None).await {
            Ok(credentials) => account.provider.read_usage(client, &credentials).await,
            Err(error) => Err(error),
        };
        let polled = chrono::Utc::now();
        let mut usage = self.usage.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.loaded(account) {
            return Err(Error::Configuration(format!("account {} is no longer loaded", account.id)));
        }
        let entry = usage.entry(account.id.clone()).or_default();
        // A failed read counts too, so the next one waits its turn.
        entry.polled = Some(polled);
        // A failed poll must not make the previous vendor report appear freshly checked.
        entry.report = None;
        entry.retry_after = result.as_ref().err().and_then(Error::retry_after);
        match result? {
            Some(reading) => {
                *entry = crate::usage::Usage { polled: Some(polled), ..reading };
                if account.provider.kind() == Kind::Subscription
                    && let Some(logs) = self.settings.logs.as_ref()
                {
                    logs.quota_sample(&account.id, account.provider.id(), entry);
                }
                Ok(entry.clone())
            }
            None => Err(Error::Configuration(format!("{} reports no usage", account.provider.label()))),
        }
    }

    /// The accounts to try, best first, as [`Self::candidates`] ranks them. When no subscription has room and the
    /// settings allow it, a banked reset is spent first. HTTP requests and WebSocket connections both choose here,
    /// so the setting holds on either transport.
    pub(crate) async fn select(
        &self,
        model: &str,
        binding: Option<&str>,
        writer: Option<&str>,
        operation: Operation,
        trace: &Trace,
    ) -> Result<Vec<Arc<Account>>> {
        let candidates = self.candidates(model, binding, writer, operation, trace);
        if self.needs_reset(&candidates) && self.redeem_for(model, writer).await {
            return self.candidates(model, binding, writer, operation, trace);
        }
        candidates
    }

    /// No subscription with room can take the request, so a banked reset may help.
    fn needs_reset(&self, candidates: &Result<Vec<Arc<Account>>>) -> bool {
        if self.config().banked_resets.redeem == Redeem::Off {
            return false;
        }
        let now = chrono::Utc::now();
        match candidates {
            Err(error) => error.status() == 429,
            Ok(candidates) => candidates.first().is_none_or(|account| {
                account.provider.kind() == Kind::ApiKey
                    || self.usage(&account.id).is_some_and(|usage| usage.exhausted(now))
            }),
        }
    }

    /// Spends a banked reset on a used-up subscription that serves the model, when its own reset is further away
    /// than the settings allow. A request only `writer` can take spends that account's reset or none. Returns
    /// whether routing should look again: a reset may have been spent, here or by a concurrent request, or a new
    /// reading may show the limit has reset.
    async fn redeem_for(&self, model: &str, writer: Option<&str>) -> bool {
        let config = self.config();
        let Ok((prefix, name)) = self.route_model(model) else { return false };
        let now = Instant::now();
        let mut serving = self
            .accounts()
            .into_iter()
            .filter(|account| {
                routable(&config, account)
                    && prefix.as_ref().map_or_else(|| self.serves(account, name), |p| p.id() == account.provider.id())
            })
            .collect::<Vec<_>>();
        // As in routing, a writer that is gone no longer holds the request.
        if let Some(id) = writer.filter(|id| serving.iter().any(|account| account.id == *id)) {
            serving.retain(|account| account.id == id);
        }
        let mut waiting = serving
            .into_iter()
            .filter(|account| {
                self.usage(&account.id).is_some_and(|usage| self.reset_due(account, &usage, Spend::UsedUp, &config))
            })
            .collect::<Vec<_>>();
        // An account read moments ago gives way to the next one. With no other, the request still waits for a reset
        // that may be in progress on it.
        let checked = self.routing().reset_checked.clone();
        waiting.sort_by_key(|account| checked.get(&account.id).is_some_and(|at| now - *at < RESET_CHECK_INTERVAL));
        match waiting.into_iter().next() {
            Some(account) => {
                self.spend_reset(&account, Spend::UsedUp).await;
                true
            }
            None => false,
        }
    }

    /// Whether this reading calls for spending one of the account's banked resets now.
    fn reset_due(
        &self,
        account: &Account,
        usage: &crate::usage::Usage,
        why: Spend,
        config: &crate::config::Config,
    ) -> bool {
        let settings = &config.banked_resets;
        if settings.redeem == Redeem::Off
            || account.provider.kind() == Kind::ApiKey
            || !routable(config, account)
            || usage.resets.is_empty()
            || usage.redeemable == Some(0)
        {
            return false;
        }
        let wall = chrono::Utc::now();
        match why {
            Spend::UsedUp => {
                let now = Instant::now();
                let cooling = self
                    .routing()
                    .cooldowns
                    .get(&account.id)
                    .and_then(|cooldowns| cooldowns.account_until(now))
                    .map(|until| wall + chrono::Duration::from_std(until - now).unwrap_or_default());
                // Only a limit the reading shows used up counts; a cooldown alone may end without a reset.
                usage
                    .exhausted_until(wall)
                    .map(|until| until.max(cooling.unwrap_or(until)))
                    .and_then(|until| (until - wall).to_std().ok())
                    .is_some_and(|wait| wait > settings.redeem_if_reset_farther_than)
            }
            Spend::Expiring => {
                settings.before_expiry_above > 0.0
                    && usage.fullest(wall) >= settings.before_expiry_above
                    && usage
                        .resets
                        .iter()
                        .filter_map(|reset| reset.expires_at)
                        .any(|at| at - wall < chrono::Duration::days(1))
            }
        }
    }

    /// Spends the account's next banked reset, if a reading taken now still calls for it. Every reset proxi spends
    /// goes through here, one at a time. A spent reset cannot be undone, so a failed reading keeps it, and an account
    /// is read at most once per [`RESET_CHECK_INTERVAL`].
    async fn spend_reset(&self, account: &Account, why: Spend) -> bool {
        let _spending = self.redeeming.lock().await;
        {
            let mut routing = self.routing();
            let now = Instant::now();
            if routing.reset_checked.get(&account.id).is_some_and(|at| now - *at < RESET_CHECK_INTERVAL) {
                return false;
            }
            routing.reset_checked.insert(account.id.clone(), now);
        }
        let usage = match self.poll_usage(account).await {
            Ok(usage) => usage,
            Err(error) => {
                tracing::warn!(account = %account.id, "keeping banked resets, since usage could not be read: {error}");
                return false;
            }
        };
        // The settings and accounts may have changed during the reading.
        let config = self.config();
        let loaded = self.accounts().iter().any(|loaded| std::ptr::eq(loaded.as_ref(), account));
        if !loaded || !self.reset_due(account, &usage, why, &config) {
            if usage.redeemable == Some(0) && !usage.resets.is_empty() {
                tracing::info!(account = %account.id, "a banked reset would refresh nothing now; keeping it");
            }
            return false;
        }
        let client = self.clients.get(account.provider.http_profile());
        let result = match account.credentials(client, None).await {
            Ok(credentials) => account.provider.redeem_reset(client, &credentials, &usage.resets[0].id).await,
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            tracing::warn!(account = %account.id, "could not spend a banked reset: {error}");
            return false;
        }
        self.routing().cooldowns.remove(&account.id);
        let reason = why.reason();
        match self.poll_usage(account).await {
            Ok(usage) => {
                let now = usage.summary(chrono::Utc::now());
                tracing::warn!(account = %account.id, "spent a banked reset, as {reason}; now {now}");
            }
            Err(_) => {
                // The upstream confirmed the reset, so the used-up windows no longer hold. Responses report new ones.
                if let Some(usage) =
                    self.usage.write().unwrap_or_else(std::sync::PoisonError::into_inner).get_mut(&account.id)
                {
                    usage.windows.clear();
                    usage.limited = false;
                    usage.resets.drain(..usage.resets.len().min(1));
                    usage.redeemable = None;
                }
                tracing::warn!(account = %account.id, "spent a banked reset, as {reason}");
            }
        }
        true
    }

    /// Spends a banked reset that expires within a day on an account already this full, rather than lose it, and
    /// logs a daily reminder of resets proxi keeps.
    pub async fn tend_resets(&self) {
        let wall = chrono::Utc::now();
        for account in self.accounts() {
            let Some(usage) = self.usage(&account.id) else { continue };
            if usage.resets.is_empty() {
                continue;
            }
            if self.reset_due(&account, &usage, Spend::Expiring, &self.config())
                && self.spend_reset(&account, Spend::Expiring).await
            {
                continue;
            }
            let remind = self.config().banked_resets.remind && {
                let mut routing = self.routing();
                let last = routing.reminded.get(&account.id).copied();
                let due = last.is_none_or(|last| last.elapsed() >= Duration::from_secs(24 * 3600));
                if due {
                    routing.reminded.insert(account.id.clone(), Instant::now());
                }
                due
            };
            if remind {
                tracing::info!(account = %account.id, "{}", usage.summary(wall));
            }
        }
    }
}
