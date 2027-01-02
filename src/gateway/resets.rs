//! Usage readings, and when proxi spends a subscription's banked resets.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::Gateway;
use super::routing::{routable, write_json};
use crate::auth::Account;
use crate::observability::Trace;
use crate::providers::{Kind, Operation, Spent};
use crate::usage::{BankedReset, ResetKind};
use crate::{Error, Result};

/// The least time between readings of one account's usage before spending a banked reset, so requests that arrive
/// while every subscription is used up do not each wait on the usage endpoint.
const RESET_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// How long after spending a reset on an account proxi spends no other on it for its own reasons. The vendor's usage
/// endpoint can lag a spend by minutes and keep reporting the limit as used up. Without this wait, the next check
/// would take that reading for a limit the first reset did not clear and spend a second grant on the same limit.
/// It is also how long a spend whose answer was lost may be asked for again. Reference: Management Center
/// RETRY_WINDOW_MS.
const RESET_SETTLE: Duration = Duration::from_secs(10 * 60);

/// How long a provider may keep a banked reset list between readings, so a reset granted and another spent between
/// two readings still shows up.
const RESET_LIST_STALE: Duration = Duration::from_secs(6 * 3600);

/// How long before a banked reset expires proxi starts trying to spend it. Expiry is checked against the wall clock
/// every minute, so each minute of this lead is another try if a reading or the redeem fails, and a Mac that wakes
/// inside it still spends the reset.
pub(crate) const EXPIRY_LEAD: Duration = Duration::from_secs(5 * 60);

/// A banked reset proxi asked for, kept in `resets.json` too: a restart must not forget that one may already be spent.
/// It is noted before the request goes out, so a request dropped with its client leaves it behind.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Claim {
    #[serde(rename = "reset")]
    id: String,
    kind: ResetKind,
    expires_at: Option<DateTime<Utc>>,
    /// Names the spend upstream, so asking again is the same one.
    request: String,
    /// While it is unknown whether the reset was spent, only that one may be asked for, until this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry: Option<DateTime<Utc>>,
    /// No other reset is spent on the account until this time.
    until: DateTime<Utc>,
}

/// How a spend ended.
enum Ended {
    Confirmed,
    Unspent,
    Unknown,
}

/// Whether a wait noted earlier still runs. A clock set back does not make it longer.
fn runs(until: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    (until - now).to_std().is_ok_and(|left| !left.is_zero() && left <= RESET_SETTLE)
}

/// Why proxi would spend a banked reset.
#[derive(Clone, Copy)]
enum Spend {
    /// The account's limit is used up, and resets later than the settings allow to wait.
    UsedUp,
    /// A reset expires within [`EXPIRY_LEAD`], and the account is already as full as the settings ask.
    Expiring,
}

impl Spend {
    /// The grant to spend among those that fit. A used-up limit takes the one that refreshes the fewest kinds of
    /// limit, so a broad grant stays for when it is needed, and then the one that expires first. A grant spent before
    /// it expires takes the one about to lapse first, whatever it covers, since the others have time left.
    fn pick<'a>(
        self,
        resets: impl Iterator<Item = &'a crate::usage::BankedReset>,
    ) -> Option<crate::usage::BankedReset> {
        let expiry =
            |reset: &crate::usage::BankedReset| reset.expires_at.unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC);
        match self {
            Self::UsedUp => resets.min_by_key(|reset| (reset.kind.broad(), expiry(reset))),
            Self::Expiring => resets.min_by_key(|reset| (expiry(reset), reset.kind.broad())),
        }
        .cloned()
    }

    fn reason(self) -> &'static str {
        match self {
            Self::UsedUp => "its limit is used up",
            Self::Expiring => "it is about to expire",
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
            if let Err(error) = self.poll_usage(account, false).await {
                tracing::debug!(account = %account.id, "could not read usage: {error}");
            }
        }))
        .await;
    }

    /// Reads the account's usage endpoint and keeps the reading. A failed read leaves the previous reading in place
    /// and returns the error, so the old reading is never taken for a new one. `fresh` lists the banked resets
    /// again, as a spend must.
    async fn poll_usage(&self, account: &Arc<Account>, fresh: bool) -> Result<crate::usage::Usage> {
        let _reading = account.reading_usage.lock().await;
        self.fetch_usage(account, fresh).await
    }

    /// Hub readers share a five-minute snapshot, including failed reads, instead of polling for every endpoint.
    pub(crate) async fn quota_report(&self, account: &Arc<Account>) -> Result<crate::usage::QuotaReport> {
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
            _ => self.fetch_usage(account, false).await?,
        };
        reading.report.ok_or_else(|| Error::Upstream {
            status: 503,
            message: "account quota is unavailable".into(),
            retry_after: None,
        })
    }

    async fn fetch_usage(&self, account: &Arc<Account>, fresh: bool) -> Result<crate::usage::Usage> {
        // Reference: Management Center fetchClaudeQuota at 64b4f5ae drops Retry-After; this wait is proxi's.
        // Every caller holds reading_usage, so a queued refresh must also respect the previous response's wait.
        if let Some(wait) = self.usage(&account.id).and_then(|usage| usage.poll_retry_after(chrono::Utc::now())) {
            return Err(Error::Upstream {
                status: 503,
                message: "usage checks deferred by the upstream".into(),
                retry_after: Some(wait),
            });
        }
        let known = self.usage(&account.id).filter(|usage| {
            !fresh
                && usage
                    .resets_read
                    .is_some_and(|at| (chrono::Utc::now() - at).to_std().is_ok_and(|age| age < RESET_LIST_STALE))
        });
        let client = self.clients.get(account.provider.http_profile());
        let result = match account.credentials(client, None).await {
            Ok(credentials) => account.provider.read_usage(client, &credentials, known.as_ref()).await,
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
        if !self.config().banked_resets.when_usage_exhausted {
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
                self.usage(&account.id)
                    .is_some_and(|usage| self.reset_due(account, &usage, Spend::UsedUp, &config).is_some())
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

    /// The banked reset this reading calls for spending now, if any.
    fn reset_due(
        &self,
        account: &Account,
        usage: &crate::usage::Usage,
        why: Spend,
        config: &crate::config::Config,
    ) -> Option<crate::usage::BankedReset> {
        let settings = &config.banked_resets;
        if account.provider.kind() == Kind::ApiKey || !routable(config, account) {
            return None;
        }
        let wall = chrono::Utc::now();
        // While it is unknown whether a reset was spent, only that one may be asked for, listed or not. Reference:
        // Management Center createResetGrantOperations, which blocks an unsettled claim until the session ends; proxi
        // has nobody to ask and goes on after ten minutes.
        let claim = self.routing().claims.get(&account.id).cloned();
        let pending = match claim {
            Some(claim) if claim.retry.is_some_and(|retry| runs(retry, wall)) => {
                Some([BankedReset { id: claim.id, expires_at: claim.expires_at, kind: claim.kind, usable: true }])
            }
            Some(claim) if runs(claim.until, wall) => return None,
            _ => None,
        };
        let spendable =
            pending.as_ref().map_or(usage.resets.as_slice(), |only| only).iter().filter(|reset| reset.usable);
        match why {
            Spend::UsedUp => {
                if !settings.when_usage_exhausted || (pending.is_none() && usage.redeemable == Some(0)) {
                    return None;
                }
                let now = Instant::now();
                let cooling = self
                    .routing()
                    .cooldowns
                    .get(&account.id)
                    .and_then(|cooldowns| cooldowns.account_until(now))
                    .map(|until| wall + chrono::Duration::from_std(until - now).unwrap_or_default());
                // Only a limit the reading shows used up counts; a cooldown alone may end without a reset.
                let waits = usage
                    .exhausted_until(wall)
                    .map(|until| until.max(cooling.unwrap_or(until)))
                    .and_then(|until| (until - wall).to_std().ok())
                    .is_some_and(|wait| wait > settings.redeem_if_reset_farther_than);
                // Deviation from Management Center, where a person picks a grant by its `type`: proxi picks one that
                // refreshes every shared limit that is used up. A grant that gives back a model's weekly limit
                // refreshes none of them. Reference: Management Center `resetGrantKind`.
                let (session, week) = usage.full_scopes(wall);
                waits.then(|| why.pick(spendable.filter(|reset| reset.kind.clears(session, week)))).flatten()
            }
            // ChatGPT's `applicable_available_count` stays 0 until a limit is reached, yet it still redeems a reset
            // then, and a reset left alone is lost. So the count does not hold back one about to expire; a refusal
            // is logged and the reset kept.
            Spend::Expiring => {
                if !settings.when_reset_expiring {
                    return None;
                }
                let lead = chrono::Duration::from_std(EXPIRY_LEAD).unwrap_or_default();
                // Only a grant that refreshes a limit this full is worth spending. The one about to expire is not
                // the first in the list, so the list's order does not choose it.
                let (session, week) = if settings.before_expiry_above <= 0.0 {
                    usage.nonzero_scopes(wall)
                } else {
                    usage.scopes_at(wall, settings.before_expiry_above)
                };
                why.pick(spendable.filter(|reset| {
                    reset.kind.refreshes(session, week)
                        && reset.expires_at.is_some_and(|at| at > wall && at - wall <= lead)
                }))
            }
        }
    }

    /// Spends the account's next banked reset, if a reading taken now still calls for it. Every reset proxi spends
    /// goes through here, one at a time. A spent reset cannot be undone, so a failed reading keeps it, and an account
    /// is read at most once per [`RESET_CHECK_INTERVAL`].
    async fn spend_reset(&self, account: &Arc<Account>, why: Spend) -> bool {
        let _spending = self.redeeming.lock().await;
        {
            let mut routing = self.routing();
            let now = Instant::now();
            if routing.reset_checked.get(&account.id).is_some_and(|at| now - *at < RESET_CHECK_INTERVAL) {
                return false;
            }
            routing.reset_checked.insert(account.id.clone(), now);
        }
        let usage = match self.poll_usage(account, true).await {
            Ok(usage) => usage,
            Err(error) => {
                tracing::warn!(account = %account.id, "keeping banked resets, since usage could not be read: {error}");
                return false;
            }
        };
        let client = self.clients.get(account.provider.http_profile());
        let credentials = match account.credentials(client, None).await {
            Ok(credentials) => credentials,
            Err(error) => {
                tracing::warn!(account = %account.id, "could not spend a banked reset: {error}");
                return false;
            }
        };
        // The settings and accounts may have changed during the reading.
        let config = self.config();
        let due = if self.loaded(account) { self.reset_due(account, &usage, why, &config) } else { None };
        let Some(reset) = due else {
            if usage.redeemable == Some(0) && !usage.resets.is_empty() {
                tracing::info!(account = %account.id, "a banked reset would refresh nothing now; keeping it");
            }
            return false;
        };
        let (request, again) = self.begin_claim(account, &reset).await;
        let result = account.provider.redeem_reset(client, &credentials, &reset.id, &request).await;
        // A refusal the second time does not say whether the first request spent it, so the claim stays.
        let unspent = if again { Ended::Unknown } else { Ended::Unspent };
        let (ended, error) = match result {
            Ok(Spent::Confirmed) => (Ended::Confirmed, None),
            Ok(Spent::Unknown(error)) => (Ended::Unknown, Some(error)),
            Ok(Spent::Refused(error)) | Err(error) => (unspent, Some(error)),
        };
        if matches!(ended, Ended::Unknown) {
            tracing::warn!(
                account = %account.id,
                "it is unknown whether a banked reset was spent, so no other is spent for now"
            );
        }
        self.end_claim(account, ended).await;
        if let Some(error) = error {
            tracing::warn!(account = %account.id, "could not spend a banked reset: {error}");
            return false;
        }
        if !self.loaded(account) {
            return true;
        }
        let reason = why.reason();
        // Only the limits this grant refreshes end. A weekly grant leaves a used-up session in place, and a model's
        // weekly grant leaves every shared limit in place, so `extra-usage = "never"` still holds for them.
        let exhausted = match self.poll_usage(account, true).await {
            Ok(usage) => {
                let now = usage.summary(chrono::Utc::now());
                tracing::warn!(account = %account.id, "spent a banked reset, as {reason}; now {now}");
                usage.exhausted(chrono::Utc::now())
            }
            Err(_) => {
                // The upstream confirmed the reset, so the limits it refreshes no longer hold. Responses report new
                // ones.
                let mut usage = self.usage.write().unwrap_or_else(std::sync::PoisonError::into_inner);
                let exhausted = if self.loaded(account) {
                    usage.get_mut(&account.id).is_none_or(|usage| {
                        usage.refresh(reset.kind);
                        if let Some(spent) = usage.resets.iter().position(|other| other.id == reset.id) {
                            usage.resets.remove(spent);
                        }
                        usage.redeemable = None;
                        // A reset the vendor does not label may have refreshed one window only, so nothing lifts.
                        reset.kind == ResetKind::Any || usage.exhausted(chrono::Utc::now())
                    })
                } else {
                    true
                };
                tracing::warn!(account = %account.id, "spent a banked reset, as {reason}");
                exhausted
            }
        };
        let _usage = self.usage.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.loaded(account) {
            self.routing().lift_after_reset(&account.id, reset.kind, exhausted);
        }
        true
    }

    /// Notes the spend, in memory and on disk, before anything is sent. Returns its request ID and whether the reset was
    /// asked for before.
    async fn begin_claim(&self, account: &Account, reset: &BankedReset) -> (String, bool) {
        let now = Utc::now();
        let until = now + RESET_SETTLE;
        let (request, again) = {
            let mut routing = self.routing();
            let old = routing.claims.get(&account.id).filter(|old| old.retry.is_some_and(|retry| runs(retry, now)));
            let (request, retry, again) = match old {
                Some(old) => (old.request.clone(), old.retry, true),
                None => (uuid::Uuid::new_v4().to_string(), Some(until), false),
            };
            let claim = Claim {
                id: reset.id.clone(),
                kind: reset.kind,
                expires_at: reset.expires_at,
                request: request.clone(),
                retry,
                until,
            };
            routing.claims.insert(account.id.clone(), claim);
            (request, again)
        };
        self.save_claims().await;
        (request, again)
    }

    async fn end_claim(&self, account: &Account, ended: Ended) {
        // An account removed meanwhile was forgotten, and its name may be another's now.
        if !self.loaded(account) {
            return;
        }
        {
            let mut routing = self.routing();
            match ended {
                Ended::Unspent => {
                    routing.claims.remove(&account.id);
                }
                Ended::Confirmed | Ended::Unknown => {
                    if let Some(claim) = routing.claims.get_mut(&account.id) {
                        if matches!(ended, Ended::Confirmed) {
                            claim.retry = None;
                        }
                        // The vendor's reading can lag from now on.
                        claim.until = Utc::now() + RESET_SETTLE;
                    }
                }
            }
        }
        self.save_claims().await;
    }

    /// Reads what an earlier run saved. Waits that ended, and accounts that are gone, are left out.
    pub(super) fn load_claims(&self) {
        let Some(path) = &self.settings.resets else { return };
        let Ok(bytes) = std::fs::read(path) else { return };
        let saved: HashMap<String, Claim> = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            tracing::warn!("ignoring the banked reset file {}: {error}", path.display());
            HashMap::new()
        });
        let now = Utc::now();
        let accounts = self.accounts();
        let known = |id: &str| accounts.iter().any(|account| account.id == id);
        self.routing().claims.extend(saved.into_iter().filter(|(id, claim)| known(id) && runs(claim.until, now)));
    }

    /// The caller holds `redeeming`, so an older copy never replaces a newer one. A failure is only logged: the reset may
    /// be about to expire.
    async fn save_claims(&self) {
        let Some(path) = self.settings.resets.clone() else { return };
        let now = Utc::now();
        let mut claims = self.routing().claims.clone();
        claims.retain(|_, claim| runs(claim.until, now));
        let saving = tokio::task::spawn_blocking(move || {
            if let Err(error) = write_json(&path, &claims) {
                tracing::warn!("could not save the banked reset file {}: {error}", path.display());
            }
        });
        let _ = saving.await;
    }

    /// Spends a banked reset within [`EXPIRY_LEAD`] of expiring on an account already this full, rather than lose
    /// it, and logs a daily reminder of resets proxi keeps. It runs every minute on the readings already taken, so
    /// it reads nothing from the upstream until a reset is about to expire, and a reset spent by hand or for a
    /// used-up limit drops out with the next reading.
    pub async fn tend_resets(&self) {
        let wall = chrono::Utc::now();
        let lead = chrono::Duration::from_std(EXPIRY_LEAD).unwrap_or_default();
        let mut lapsing = std::collections::HashSet::new();
        for account in self.accounts() {
            let Some(usage) = self.usage(&account.id) else { continue };
            let config = self.config();
            // One whose answer was lost may be gone from the list and still has to be asked for.
            if self.reset_due(&account, &usage, Spend::Expiring, &config).is_some()
                && self.spend_reset(&account, Spend::Expiring).await
            {
                continue;
            }
            if usage.resets.is_empty() {
                continue;
            }
            // A reset that lapses while proxi keeps it should never go unnoticed, but one note per reset is enough.
            let soon =
                usage.resets.iter().filter(|reset| reset.expires_at.is_some_and(|at| at > wall && at - wall <= lead));
            if let Some(reset) = soon.min_by_key(|reset| reset.expires_at)
                && config.banked_resets.when_reset_expiring
                && routable(&config, &account)
            {
                lapsing.insert(reset.id.clone());
                if self.routing().lapse_noted.insert(reset.id.clone()) {
                    let at = reset.expires_at.unwrap_or(wall).with_timezone(&chrono::Local).format("%H:%M");
                    tracing::warn!(account = %account.id, "a banked reset expires at {at} and is not being spent");
                }
            }
            let remind = {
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
        self.routing().lapse_noted.retain(|id| lapsing.contains(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Settings;
    use crate::auth::{Credentials, Secret, Store};
    use crate::providers::Registry;
    use crate::usage::{BankedReset, Usage, Window};

    #[test]
    fn a_spend_keeps_the_account_from_another_for_the_settle_period() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("auth"));
        let credentials = Credentials {
            access_token: Secret::new("token"),
            refresh_token: Some(Secret::new("refresh")),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            ..Credentials::default()
        };
        store.insert("anthropic-oauth", credentials, Some("claude")).unwrap();
        let config = crate::config::Config::default();
        let gateway = Gateway::load(Registry::builtins(), store, Settings { config, ..Settings::default() }).unwrap();
        let account = gateway.accounts().pop().unwrap();
        let wall = chrono::Utc::now();
        let usage = Usage {
            windows: vec![Window {
                used: 1.0,
                length: Duration::from_secs(7 * 86_400),
                resets_at: wall + chrono::Duration::days(5),
            }],
            resets: vec![BankedReset::new("spare".into(), Some(wall + chrono::Duration::minutes(5)))],
            ..Usage::default()
        };
        let config = gateway.config();
        for why in [Spend::UsedUp, Spend::Expiring] {
            assert!(gateway.reset_due(&account, &usage, why, &config).is_some());
        }

        let claim = |until| Claim {
            id: "other".into(),
            kind: ResetKind::Any,
            expires_at: None,
            request: "request".into(),
            retry: None,
            until,
        };
        gateway.routing().claims.insert(account.id.clone(), claim(Utc::now() + RESET_SETTLE));
        for why in [Spend::UsedUp, Spend::Expiring] {
            assert!(gateway.reset_due(&account, &usage, why, &config).is_none());
        }

        // A wait that ended holds nothing back, and neither does one a clock set back has made longer.
        gateway.routing().claims.insert(account.id.clone(), claim(Utc::now()));
        for why in [Spend::UsedUp, Spend::Expiring] {
            assert!(gateway.reset_due(&account, &usage, why, &config).is_some());
        }
        gateway.routing().claims.insert(account.id.clone(), claim(Utc::now() + RESET_SETTLE * 2));
        for why in [Spend::UsedUp, Spend::Expiring] {
            assert!(gateway.reset_due(&account, &usage, why, &config).is_some());
        }
    }
}
