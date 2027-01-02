//! Which accounts may take a request, in what order, and how failures cool them down.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::Gateway;
use super::stream::Refusal;
use crate::auth::Account;
use crate::config::{ApiKeys, ExtraUsage, Strategy};
use crate::observability::Trace;
use crate::providers::{Failure, Kind, Operation, Provider, Scope};
use crate::{Error, Result};

const PIN_TTL: Duration = Duration::from_secs(3600);
/// How long a compaction's writer is remembered across restarts. Codex resumes a session days later.
const COMPACTION_TTL: Duration = Duration::from_secs(30 * 24 * 3600);
const MAX_COOLDOWN: Duration = Duration::from_secs(7 * 24 * 3600);
const MIN_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(10);
/// When no account can serve a model, one cooling for longer than this is tried once per interval.
const PROBE_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Accounts cooling down, each with the time it can serve again.
type Cooling = Vec<(Arc<Account>, Instant)>;

/// The accounts that serve a model, by what they can do for a request now.
struct Pool {
    candidates: Vec<Arc<Account>>,
    cooling: Cooling,
    /// Out of rotation until the user signs in again, so no wait or probe applies.
    unauthorized: Vec<Arc<Account>>,
    /// Out of rotation until their login changes, so no wait or check applies.
    suspended: Vec<Arc<Account>>,
}

struct Binding {
    account: String,
    used: Instant,
}

/// A hash of the latest ChatGPT compaction in a Responses request.
fn compaction_key(body: &serde_json::Value) -> Option<String> {
    use sha2::Digest;
    let content = body["input"].as_array()?.iter().rev().find_map(crate::compaction::sealed)?;
    Some(format!("{:x}", sha2::Sha256::digest(content.as_bytes())))
}

/// Keeps a session on an account, forgetting the least recently used session past a bound.
/// Replaces a state file as a whole. Its data is on the disk before it takes the old one's place.
pub(super) fn write_json(path: &std::path::Path, value: &impl serde::Serialize) -> Result<()> {
    let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut temp, value)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn pin(bindings: &mut HashMap<String, Binding>, key: &str, account: &str) {
    if bindings.len() >= 2048
        && !bindings.contains_key(key)
        && let Some(oldest) = bindings.iter().min_by_key(|(_, binding)| binding.used).map(|(key, _)| key.clone())
    {
        bindings.remove(&oldest);
    }
    bindings.insert(key.into(), Binding { account: account.into(), used: Instant::now() });
}

#[derive(Clone, Copy)]
pub(super) struct Dispatch {
    login: u64,
    sequence: u64,
    started: Instant,
}

#[derive(Default)]
struct Cooldown {
    recovered: Option<Instant>,
    until: Option<Instant>,
    strikes: u32,
    status: u16,
    /// The last dispatch sent before this cooldown began. A success from it or an earlier one does not prove the
    /// account recovered.
    after: u64,
    /// The account's credential generation, when its own credentials failed and nothing else did since. New
    /// credentials, as from signing in again, end the cooldown. Reference: CLIProxyAPI 21553509.
    credentials: Option<u64>,
    /// The provider's description of the plan limit that set `until`, for answers given while it lasts.
    plan_limit: Vec<(String, String)>,
}

impl Cooldown {
    fn active(&self, now: Instant) -> Option<Instant> {
        self.until.filter(|until| *until > now)
    }

    /// Clears the cooldown after a success, unless the request was sent before the cooldown began.
    /// Reference: CLIProxyAPI 35af74f9.
    fn recover(&mut self, dispatch: Dispatch, now: Instant) {
        if let Some(until) = self.until
            && dispatch.sequence > self.after
            && !self.stale(dispatch, now)
        {
            // Two attempts begun after expiry can disagree. The failure still counts in that case.
            *self = Self { recovered: Some(until.min(dispatch.started)), ..Self::default() };
        }
    }

    // Reference: CLIProxyAPI 811425bc. An older failure cannot reinstate a limit after recovery or expiry.
    fn stale(&self, dispatch: Dispatch, now: Instant) -> bool {
        self.recovered.is_some_and(|at| dispatch.started < at)
            || self.until.is_some_and(|until| dispatch.started < until && until <= now)
    }
}

#[derive(Default)]
pub(super) struct AccountCooldowns {
    reset: Option<Instant>,
    account: Cooldown,
    models: HashMap<String, Cooldown>,
    /// When the account last failed or was checked for an early end of a long cooldown.
    probed: Option<Instant>,
}

impl AccountCooldowns {
    /// When the account can serve this model again, if it is cooling down.
    fn until(&self, model: &str, now: Instant) -> Option<Instant> {
        self.account.active(now).max(self.models.get(model).and_then(|cooldown| cooldown.active(now)))
    }

    /// When the whole account can serve again, if it is cooling down.
    pub(super) fn account_until(&self, now: Instant) -> Option<Instant> {
        self.account.active(now)
    }
}

#[derive(Default)]
pub(super) struct Routing {
    cursor: usize,
    bindings: HashMap<String, Binding>,
    /// Each session's latest account across models, so a Codex review can join the thread it reviews.
    threads: HashMap<String, Binding>,
    /// The account that wrote each ChatGPT compaction, by a hash of its `encrypted_content`.
    compactions: HashMap<String, Binding>,
    /// Entries outlive their expiry so repeated failures back off further. Success clears them.
    pub(super) cooldowns: HashMap<String, AccountCooldowns>,
    /// Accounts whose credentials failed authentication, each with the login that failed. No wait fixes a dead grant,
    /// so these never cool down as rate limits, are never probed, and stay out of rotation even if an in-flight
    /// request finishes, until the account's login changes. Reference: CLIProxyAPI c163bae4.
    unauthorized: HashMap<String, u64>,
    /// Accounts the upstream suspended, each with the login it was suspended on. A suspension has no end time and no
    /// probe: it lifts only when the account's login changes. It is kept in memory, so a restart learns of it again
    /// from the account's next refusal. Persisting it would need a new file.
    suspended: HashMap<String, u64>,
    /// When a failed background token renewal is tried again, by account ID.
    pub(super) renewals: HashMap<String, Instant>,
    /// When each account's banked resets were last mentioned in the log.
    pub(super) reminded: HashMap<String, Instant>,
    /// When each account's usage was last read to decide on spending a banked reset.
    pub(super) reset_checked: HashMap<String, Instant>,
    /// The banked reset proxi last asked for on each account.
    pub(super) claims: HashMap<String, super::resets::Claim>,
    /// Banked resets about to expire that proxi has said it is not spending.
    pub(super) lapse_noted: HashSet<String>,
    /// Requests in flight on each account, by account ID.
    busy: HashMap<String, Arc<AtomicUsize>>,
}

impl Routing {
    /// Ends a suspension or rejected-credential hold once the account has a new login, and a temporary credential
    /// cooldown once it has new credentials.
    fn renewed(&mut self, account: &Account) {
        if self.suspended.get(&account.id).is_some_and(|login| *login != account.login()) {
            self.suspended.remove(&account.id);
            tracing::info!(account = %account.id, "account has a new login and is back in rotation");
        }
        if self.unauthorized.get(&account.id).is_some_and(|login| *login != account.login()) {
            self.unauthorized.remove(&account.id);
            self.renewals.remove(&account.id);
            tracing::info!(account = %account.id, "account has a new login and is back in rotation");
        }
        let Some(cooldowns) = self.cooldowns.get_mut(&account.id) else { return };
        if cooldowns.account.credentials.is_some_and(|generation| generation != account.generation()) {
            cooldowns.account = Cooldown { recovered: Some(Instant::now()), ..Default::default() };
            self.renewals.remove(&account.id);
            tracing::info!(account = %account.id, "account has new credentials and is back in rotation");
        }
    }

    /// Whether the account is out of rotation until its credentials change: they failed, or the upstream suspended it.
    pub(super) fn credentials_failed(&self, account: &Account) -> bool {
        self.suspended.contains_key(&account.id)
            || self.unauthorized.contains_key(&account.id)
            || self.cooldowns.get(&account.id).is_some_and(|cooldowns| {
                cooldowns.account.credentials.is_some() && cooldowns.account.active(Instant::now()).is_some()
            })
    }

    /// Ends the cooldowns a spent banked reset of `kind` fixed, and no others. A reset of every limit ends them all.
    /// One for the week or the session, or one the vendor does not label, ends the account's own cooldown only when
    /// `exhausted` says nothing else is used up, since the cooldown does not say which limit set it. After a failed
    /// reading `exhausted` is true for an unlabeled reset, so it lifts nothing until a reading or a response decides.
    /// Model cooldowns stay: they are not about shared limits.
    pub(super) fn lift_after_reset(&mut self, id: &str, kind: crate::usage::ResetKind, exhausted: bool) {
        use crate::usage::ResetKind;
        match kind {
            ResetKind::Full => {
                self.cooldowns
                    .insert(id.into(), AccountCooldowns { reset: Some(Instant::now()), ..Default::default() });
            }
            ResetKind::Any | ResetKind::Weekly | ResetKind::Session if !exhausted => {
                self.cooldowns.entry(id.into()).or_default().account =
                    Cooldown { recovered: Some(Instant::now()), ..Default::default() };
            }
            ResetKind::Any | ResetKind::Weekly | ResetKind::Session | ResetKind::ModelWeekly => {}
        }
    }

    /// Forgets an account's state, as when it is removed or a new account takes its name.
    pub(super) fn forget(&mut self, id: &str) {
        self.cooldowns.remove(id);
        self.unauthorized.remove(id);
        self.suspended.remove(id);
        self.renewals.remove(id);
        self.reminded.remove(id);
        self.reset_checked.remove(id);
        self.claims.remove(id);
        self.busy.remove(id);
        self.bindings.retain(|_, binding| binding.account != id);
        self.threads.retain(|_, binding| binding.account != id);
        self.compactions.retain(|_, binding| binding.account != id);
    }
}

/// What [`Gateway::pool_state`] found for a model.
pub(super) enum PoolState {
    /// An account the request has not been to can take it now.
    Open,
    /// Only accounts the request already went to can take it now.
    Retried,
    /// No account can take it until this wait ends; the headers describe an account-wide plan limit behind it.
    Recovers(Duration, Vec<(String, String)>, String),
    /// No wait ends with an account available, as when only suspended accounts are left.
    Stuck,
}

/// Explain mixed failures without exposing account names or upstream error bodies. Count each account once,
/// by the hold that ends last. Reference: CLIProxyAPI 47db84b AuthUnavailableBlockingSummary.
fn blocking_summary(
    routing: &Routing,
    model: &str,
    cooling: &Cooling,
    unauthorized: usize,
    suspended: usize,
) -> String {
    let (mut overload, mut quota, mut other) = (0, 0, 0);
    for (account, until) in cooling {
        let hold = routing.cooldowns.get(&account.id).and_then(|holds| {
            std::iter::once(&holds.account).chain(holds.models.get(model)).find(|hold| hold.until == Some(*until))
        });
        match hold.map(|hold| hold.status) {
            None | Some(429) => quota += 1,
            Some(502 | 503 | 529) => overload += 1,
            Some(_) => other += 1,
        }
    }
    let counts = [
        ("temporary overload", overload),
        ("quota cooldown", quota),
        ("need login", unauthorized),
        ("suspended", suspended),
        ("other", other),
    ];
    let present = counts.into_iter().filter(|(_, count)| *count > 0);
    if present.clone().count() < 2 {
        return String::new();
    }
    let reasons = present.map(|(reason, count)| format!("{reason} ({count})")).collect::<Vec<_>>();
    format!(" (blocked: {})", reasons.join(", "))
}

/// When the soonest cooling account recovers, and the plan-limit headers when an account-wide cooldown that ends
/// then speaks for the whole wait.
fn recovery(
    routing: &Routing,
    cooling: &[(Arc<Account>, Instant)],
    now: Instant,
) -> Option<(Instant, Vec<(String, String)>)> {
    let soonest = cooling.iter().map(|(_, until)| *until).min()?;
    let plan_limit = cooling
        .iter()
        .find_map(|(account, until)| {
            let cooldown = &routing.cooldowns.get(&account.id)?.account;
            (*until == soonest && cooldown.active(now) == Some(soonest)).then(|| cooldown.plan_limit.clone())
        })
        .unwrap_or_default();
    Some((soonest, plan_limit))
}

/// The wait as ` (resets in 2h17m)`, in the message because Claude Code ignores Retry-After. The time rounds up to
/// the minute, so it is never early. Reference: CLIProxyAPI e458999b toClaudeErrorWithRetryAfter.
pub(super) fn resets_in(wait: Duration) -> String {
    let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
    let text = if seconds < 60 {
        format!("{seconds}s")
    } else {
        match seconds.div_ceil(60) {
            minutes @ 0..60 => format!("{minutes}m"),
            minutes => format!("{}h{:02}m", minutes / 60, minutes % 60),
        }
    };
    format!(" (resets in {text})")
}

/// Whether the settings let routing use the account at all.
pub(super) fn routable(config: &crate::config::Config, account: &Account) -> bool {
    !config.account(&account.id).disabled
        && !(account.provider.kind() == Kind::ApiKey && config.routing.api_keys == ApiKeys::Off)
}

/// How many accounts one request has tried, by routing tier.
#[derive(Default)]
pub(crate) struct Tries(HashMap<u8, usize>);

/// What the gateway does after one account's attempt fails.
pub(crate) enum Attempt {
    /// Another account may succeed.
    Next(Error),
    /// Return this error to the client.
    Stop(Error),
}

impl From<Error> for Attempt {
    fn from(error: Error) -> Self {
        Self::Stop(error)
    }
}

/// One request in flight on an account, which ranking uses to break ties.
pub(crate) struct Busy(Arc<AtomicUsize>);

#[cfg(test)]
impl Busy {
    pub(super) fn inert() -> Self {
        Self(Arc::new(AtomicUsize::new(1)))
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A generic 404 this long after the last rest ended starts the ladder over.
const NOT_FOUND_IDLE: Duration = Duration::from_secs(30 * 60);

/// Defaults when the upstream gives no reset time. Reference: CLIProxyAPI MarkResult at 905e70c4.
fn default_cooldown(status: u16, strikes: u32) -> Duration {
    const MAX_BACKOFF: Duration = Duration::from_secs(30 * 60);
    match status {
        401..=403 => MAX_BACKOFF,
        // Repeated rate limits back off exponentially: 1 s, 2 s, 4 s, and so on.
        429 => Duration::from_secs(1 << strikes.saturating_sub(1).min(11)).min(MAX_BACKOFF),
        // A model Antigravity answered with a generic 404, which usually has it again soon. Reference: CLIProxyAPI
        // 49b2593c, antigravityTransientNotFoundBackoffSteps. An unsupported model names its own wait.
        404 => {
            Duration::from_secs([30, 60, 120, 240, 900, 3600, 12 * 3600][(strikes.saturating_sub(1) as usize).min(6)])
        }
        status if transient(status) => Duration::from_secs(10),
        _ => Duration::from_secs(60),
    }
}

/// A server error or overload, which usually passes quickly and says nothing about the account.
pub(super) fn transient(status: u16) -> bool {
    matches!(status, 500 | 502 | 503 | 504 | 529)
}

impl Gateway {
    /// Keep model namespaces intact. Otherwise a leading provider ID selects the upstream.
    pub(super) fn route_model<'a>(&self, model: &'a str) -> Result<(Option<Arc<dyn Provider>>, &'a str)> {
        let Some((prefix, name)) = model.split_once('/') else { return Ok((None, model)) };
        let listed = self.listed.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.accounts().iter().filter_map(|account| listed.get(&account.id)).any(|list| list.contains(model)) {
            return Ok((None, model));
        }
        drop(listed);
        let Some(provider) = self.registry.get(prefix) else {
            if self.accounts().iter().any(|account| self.serves(account, model)) {
                return Ok((None, model));
            }
            return Err(Error::InvalidRequest("unknown provider prefix".into()));
        };
        let name = if !provider.accepts_model(name) && provider.accepts_model(model) { model } else { name };
        Ok((Some(provider), name))
    }

    /// Whether an account serves a model named without a provider prefix: its upstream list when it has one,
    /// otherwise its provider's naming rules.
    pub(super) fn serves(&self, account: &Account, model: &str) -> bool {
        let listed = self.listed.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        match listed.get(&account.id) {
            Some(listed) if account.provider.lists_every_model() => listed.contains(model),
            Some(listed) => listed.contains(model) || account.provider.accepts_model(model),
            None => account.provider.accepts_model(model),
        }
    }

    /// Only the members this account's catalog lists for the requested family.
    pub(super) fn listed_variants(&self, account: &Account, model: &str) -> Vec<String> {
        let listed = self.listed.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        listed.get(&account.id).and_then(|list| list.variants.get(model)).cloned().unwrap_or_default()
    }

    /// The account that wrote the latest ChatGPT compaction a request carries. Only that account can read it, and
    /// another one fails the request or answers without the conversation it summarized. The first request carrying
    /// it comes from the session that compacted, so the account that session is on wrote it. Reference: magpie
    /// native_compaction.go.
    pub(crate) async fn compacted_on(&self, binding: Option<&str>, body: &serde_json::Value) -> Option<String> {
        let key = compaction_key(body)?;
        let (account, save) = {
            let mut routing = self.routing();
            if let Some(writer) = routing.compactions.get_mut(&key) {
                writer.used = Instant::now();
                return Some(writer.account.clone());
            }
            let binding = binding?;
            let session = binding.rsplit_once(':').map_or(binding, |(_, session)| session);
            let account = routing
                .bindings
                .get(binding)
                .or_else(|| routing.threads.get(session))
                .filter(|pin| pin.used.elapsed() < PIN_TTL)?
                .account
                .clone();
            tracing::info!(account = %account, "conversation compacted; it stays on the account that compacted it");
            pin(&mut routing.compactions, &key, &account);
            (account, true)
        };
        if save {
            self.save_compactions().await;
        }
        Some(account)
    }

    /// Notes the account a WebSocket turn carrying a compaction went to, since later turns on the connection reuse
    /// its account without being routed.
    pub(crate) async fn compacted_with(&self, account: &Account, body: &serde_json::Value) {
        if let Some(key) = compaction_key(body) {
            let save = {
                let mut routing = self.routing();
                if !routing.compactions.contains_key(&key) {
                    pin(&mut routing.compactions, &key, &account.id);
                    true
                } else {
                    false
                }
            };
            if save {
                self.save_compactions().await;
            }
        }
    }

    /// Restores the compaction writers an earlier run saved, so a restart does not send a conversation to an
    /// account that cannot read it. Writers no longer saved as accounts are left out.
    pub(super) fn load_compactions(&self) {
        let Some(path) = &self.settings.compactions else { return };
        let saved: HashMap<String, (String, u64)> = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                tracing::warn!("ignoring the compaction file {}: {error}", path.display());
                HashMap::new()
            }),
            Err(_) => return,
        };
        let now = unix_now();
        let accounts: HashSet<String> = self
            .accounts
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|a| a.id.clone())
            .collect();
        let mut routing = self.routing();
        for (key, (account, used)) in saved {
            let age = Duration::from_secs(now.saturating_sub(used));
            if age < COMPACTION_TTL && accounts.contains(&account) {
                let used = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
                routing.compactions.insert(key, Binding { account, used });
            }
        }
    }

    /// Writes the compaction writers off the async worker threads, each with when it was last used.
    async fn save_compactions(&self) {
        let Some(path) = self.settings.compactions.clone() else { return };
        let lock = self.saving_compactions.clone();
        let routing = self.routing.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _saving = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let mono_now = Instant::now();
            let now = unix_now();
            let saved: HashMap<String, (String, u64)> = routing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .compactions
                .iter()
                .map(|(key, pin)| {
                    let age = mono_now.saturating_duration_since(pin.used).as_secs();
                    (key.clone(), (pin.account.clone(), now.saturating_sub(age)))
                })
                .collect();
            if let Err(error) = write_json(&path, &saved) {
                tracing::warn!("could not save the compaction file {}: {error}", path.display());
            }
        })
        .await;
    }

    /// Splits the accounts that serve `model` into those that can take a request now, those cooling down until a
    /// time, and those suspended. An account whose plan limit is used up counts as cooling unless extra usage is
    /// allowed.
    #[allow(clippy::too_many_arguments)]
    fn pool(
        &self,
        config: &crate::config::Config,
        routing: &mut Routing,
        usage: &HashMap<String, crate::usage::Usage>,
        provider: Option<&Arc<dyn Provider>>,
        model: &str,
        operation: Operation,
        now: Instant,
        wall: chrono::DateTime<chrono::Utc>,
    ) -> Pool {
        let mut pool =
            Pool { candidates: Vec::new(), cooling: Vec::new(), unauthorized: Vec::new(), suspended: Vec::new() };
        for account in self.accounts().into_iter().filter(|account| {
            routable(config, account)
                && account.provider.handles(if operation == Operation::WebSocket {
                    Operation::Generate
                } else {
                    operation
                })
                && provider
                    .as_ref()
                    .map_or_else(|| self.serves(account, model), |provider| provider.id() == account.provider.id())
        }) {
            routing.renewed(&account);
            if routing.suspended.contains_key(&account.id) {
                pool.suspended.push(account);
                continue;
            }
            if routing.unauthorized.contains_key(&account.id) {
                pool.unauthorized.push(account);
                continue;
            }
            // A used-up plan limit would run on paid extra usage, which is off unless the config allows it.
            let exhausted = (config.routing.extra_usage == ExtraUsage::Never)
                .then(|| usage.get(&account.id).and_then(|usage| usage.exhausted_until(wall)))
                .flatten()
                .and_then(|until| (until - wall).to_std().ok())
                .map(|wait| now + wait);
            match routing.cooldowns.get(&account.id).and_then(|cooldowns| cooldowns.until(model, now)).max(exhausted) {
                Some(until) => pool.cooling.push((account, until)),
                None => pool.candidates.push(account),
            }
        }
        pool
    }

    /// How long until a pool with no uncooled account for `model` has one again, and the plan-limit headers when an
    /// account-wide cooldown sets that time. `None` while any account can take the request, or when only suspended
    /// accounts are left, since no wait ends a suspension.
    /// Reference: CLIProxyAPI 4da9f685 earliestPoolCooldownForModelAt.
    pub(super) fn pool_recovery(
        &self,
        model: &str,
        writer: Option<&str>,
        operation: Operation,
    ) -> Option<(Duration, Vec<(String, String)>)> {
        match self.pool_state(model, writer, operation, &[]) {
            PoolState::Recovers(wait, headers, _) => Some((wait, headers)),
            PoolState::Open | PoolState::Retried | PoolState::Stuck => None,
        }
    }

    /// Whether an account can take a request for `model` now, and if not, when one can. `tried` are the accounts
    /// this request already went to.
    pub(super) fn pool_state(
        &self,
        model: &str,
        writer: Option<&str>,
        operation: Operation,
        tried: &[String],
    ) -> PoolState {
        let Ok((provider, model)) = self.route_model(model) else { return PoolState::Stuck };
        let config = &self.config();
        let usage = self.usage.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (now, wall) = (Instant::now(), chrono::Utc::now());
        let mut routing = self.routing();
        let Pool { candidates, mut cooling, unauthorized, suspended } =
            self.pool(config, &mut routing, &usage, provider.as_ref(), model, operation, now, wall);
        // As in routing, a writer that is gone no longer holds the request.
        let writer = writer.filter(|id| {
            candidates
                .iter()
                .chain(unauthorized.iter())
                .chain(suspended.iter())
                .chain(cooling.iter().map(|(account, _)| account))
                .any(|account| account.id == *id)
        });
        let open = |candidates: &mut dyn Iterator<Item = &Arc<Account>>| {
            let mut found = PoolState::Stuck;
            for account in candidates {
                if !tried.contains(&account.id) {
                    return PoolState::Open;
                }
                found = PoolState::Retried;
            }
            found
        };
        if let Some(id) = writer {
            if let state @ (PoolState::Open | PoolState::Retried) =
                open(&mut candidates.iter().filter(|account| account.id == id))
            {
                return state;
            }
            cooling.retain(|(account, _)| account.id == id);
        } else if let state @ (PoolState::Open | PoolState::Retried) = open(&mut candidates.iter()) {
            return state;
        }
        let Some((until, plan_limit)) = recovery(&routing, &cooling, now) else { return PoolState::Stuck };
        if writer.is_some() {
            return PoolState::Recovers(until - now, Vec::new(), String::new());
        }
        let summary = blocking_summary(&routing, model, &cooling, unauthorized.len(), suspended.len());
        PoolState::Recovers(until - now, plan_limit, summary)
    }

    /// The accounts to try, best first. `writer` is the only account that can read a compaction the request carries,
    /// while it is still saved.
    pub(crate) fn candidates(
        &self,
        model: &str,
        binding: Option<&str>,
        writer: Option<&str>,
        operation: Operation,
        trace: &Trace,
    ) -> Result<Vec<Arc<Account>>> {
        let (provider, model) = self.route_model(model)?;
        let config = &self.config();
        let usage = self.usage.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        let wall = chrono::Utc::now();
        let mut routing = self.routing();
        routing.bindings.retain(|_, pin| now.saturating_duration_since(pin.used) < PIN_TTL);
        routing.threads.retain(|_, pin| now.saturating_duration_since(pin.used) < PIN_TTL);
        let Pool { mut candidates, mut cooling, mut unauthorized, mut suspended } =
            self.pool(config, &mut routing, &usage, provider.as_ref(), model, operation, now, wall);
        let writer = writer.filter(|id| {
            candidates
                .iter()
                .chain(unauthorized.iter())
                .chain(suspended.iter())
                .chain(cooling.iter().map(|(account, _)| account))
                .any(|account| account.id == *id)
        });
        if let Some(id) = writer {
            candidates.retain(|account| account.id == id);
            cooling.retain(|(account, _)| account.id == id);
            unauthorized.retain(|account| account.id == id);
            suspended.retain(|account| account.id == id);
        }
        let out_of_quota = |account: &Account| {
            config.routing.extra_usage == ExtraUsage::Never
                && usage.get(&account.id).is_some_and(|usage| usage.exhausted(wall))
        };
        // A long cooldown can end early, as when a subscription limit resets ahead of schedule or the user adds
        // credit. With nothing else to try, one request per interval checks instead of waiting it out. An account
        // whose readings show a used-up limit is not checked: with extra usage off, the check would be billed as
        // extra usage, and the next reading shows when the limit has reset.
        if candidates.is_empty()
            && let Some((account, _)) = cooling.iter().find(|(account, until)| {
                !out_of_quota(account)
                    && *until - now > PROBE_INTERVAL
                    && routing
                        .cooldowns
                        .get(&account.id)
                        .is_some_and(|cooldowns| cooldowns.probed.is_none_or(|probed| now - probed >= PROBE_INTERVAL))
            })
        {
            routing.cooldowns.get_mut(&account.id).expect("cooling account").probed = Some(now);
            tracing::info!(account = %account.id, model, "checking whether a long cooldown has ended");
            trace.event("cooldown_probe", serde_json::json!({"account":account.id}));
            candidates.push(account.clone());
        }
        let (soonest, plan_limit) = recovery(&routing, &cooling, now).unzip();
        let plan_limit = plan_limit.unwrap_or_default();
        let skipped = trace.enabled().then(|| {
            cooling
                .iter()
                .filter(|(account, _)| !candidates.iter().any(|candidate| candidate.id == account.id))
                .map(|(account, until)| {
                    let reason = if out_of_quota(account) { "quota" } else { "cooldown" };
                    serde_json::json!({"account":account.id,"reason":reason,
                        "retry_after_seconds":until.saturating_duration_since(now).as_secs()})
                })
                .chain(
                    unauthorized
                        .iter()
                        .map(|account| serde_json::json!({"account":account.id,"reason":"unauthorized"})),
                )
                .chain(suspended.iter().map(|account| serde_json::json!({"account":account.id,"reason":"suspended"})))
                .collect::<Vec<_>>()
        });
        if candidates.is_empty() {
            trace.event("routing", serde_json::json!({"strategy":format!("{:?}",config.routing.strategy), "candidates":[], "ranking":[], "skipped":skipped}));
            let summary = blocking_summary(&routing, model, &cooling, unauthorized.len(), suspended.len());
            if !summary.is_empty() {
                return Err(Error::Upstream {
                    status: if soonest.is_some() { 503 } else { 401 },
                    message: format!("no account available for {model}{summary}"),
                    retry_after: soonest.map(|until| Duration::from_secs((until - now).as_secs() + 1)),
                });
            }
            // Cooling accounts recover by themselves, so clients get a rate limit they can wait out.
            return Err(match soonest {
                Some(until) if !plan_limit.is_empty() && writer.is_none() => Error::PlanLimit {
                    message: format!("all accounts for {model} are cooling down{}", resets_in(until - now)),
                    retry_after: Duration::from_secs((until - now).as_secs() + 1),
                    headers: plan_limit,
                },
                Some(until) => Error::Upstream {
                    status: 429,
                    message: match writer {
                        Some(id) => format!(
                            "this conversation was compacted on {id}, the only account that can read it, and {id} is \
                             cooling down{}",
                            resets_in(until - now)
                        ),
                        None => format!("all accounts for {model} are cooling down{}", resets_in(until - now)),
                    },
                    retry_after: Some(Duration::from_secs((until - now).as_secs() + 1)),
                },
                // No wait fixes rejected credentials, so the client gets 401 and stops instead of retrying a fake 429.
                None if !unauthorized.is_empty() => Error::Upstream {
                    status: 401,
                    message: match writer {
                        Some(id) => format!(
                            "this conversation was compacted on {id}, the only account that can read it, and {id} \
                             must sign in again"
                        ),
                        None => format!("all accounts for {model} need to sign in again; run `proxi login`"),
                    },
                    retry_after: None,
                },
                // No wait ends a suspension, so the client is told to stop, not to retry.
                None if !suspended.is_empty() => Error::Upstream {
                    status: 403,
                    message: match writer {
                        Some(id) => format!(
                            "this conversation was compacted on {id}, the only account that can read it, and {id} is \
                             suspended by its provider"
                        ),
                        None => format!(
                            "all accounts for {model} are suspended by their provider; they return to rotation when \
                             you sign in to them again"
                        ),
                    },
                    retry_after: None,
                },
                None => Error::Upstream {
                    status: 503,
                    message: format!("no saved account serves {model}"),
                    retry_after: None,
                },
            });
        }
        let strategy = config.routing.strategy;
        if strategy == Strategy::FillFirst {
            candidates.sort_by(|a, b| a.id.cmp(&b.id));
        } else {
            let rotation = routing.cursor % candidates.len();
            routing.cursor = routing.cursor.wrapping_add(1);
            candidates.rotate_left(rotation);
        }
        // Subscriptions come first, and API keys only after them. Within a tier, accounts near a limit and then
        // accounts on extra usage go last, and the strategy ranks the rest.
        let rank = |account: &Arc<Account>| {
            let settings = config.account(&account.id);
            let usage = usage.get(&account.id);
            // A banked reset that proxi may spend on exhaustion makes running close to the limit safe.
            let resettable =
                config.banked_resets.when_usage_exhausted && usage.is_some_and(|usage| !usage.resets.is_empty());
            let bucket = if usage.is_some_and(|usage| usage.exhausted(wall)) {
                2
            } else if usage.is_some_and(|usage| usage.fullest(wall) >= config.routing.avoid_above) && !resettable {
                1
            } else {
                0
            };
            let score = match strategy {
                Strategy::FillFirst => -(settings.order.unwrap_or(i64::MAX / 2) as f64),
                strategy => crate::usage::score(strategy, usage, settings.weight, config.routing.weekly_pacing, wall),
            };
            // Among accounts that rank the same, the one with fewer requests in flight goes first, so concurrent
            // requests spread out. Fill-first keeps its order, so it still fills one account at a time. Reference:
            // LiteLLM least_busy.
            let busy = match strategy {
                Strategy::FillFirst => 0,
                _ => routing.busy.get(&account.id).map_or(0, |count| count.load(Ordering::Relaxed)),
            };
            (account.provider.kind().priority(), bucket, score, busy)
        };
        let mut ranked = candidates.into_iter().map(|account| (rank(&account), account)).collect::<Vec<_>>();
        ranked
            .sort_by(|(a, _), (b, _)| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(b.2.total_cmp(&a.2)).then(a.3.cmp(&b.3)));
        // A session stays on its account only while no better tier is available, so a session that failed over to
        // an API key returns to a subscription once one recovers. It never moves onto extra usage.
        let best = ranked[0].0.0;
        if let Some(binding) = binding
            && let Some(pin) = routing.bindings.get_mut(binding)
            && let Some(index) = ranked.iter().position(|((priority, bucket, ..), account)| {
                account.id == pin.account && *priority == best && *bucket < 2
            })
        {
            pin.used = Instant::now();
            // The others keep their ranking behind it, so a failover still tries the best of them first.
            ranked[..=index].rotate_right(1);
        }
        let diagnostics = trace.enabled().then(|| {
            serde_json::json!({
                "strategy":format!("{strategy:?}"),
                "candidates":ranked.iter().map(|(_,account)| account.id.as_str()).collect::<Vec<_>>(),
                "ranking":ranked.iter().map(|((priority,bucket,score,busy),account)| serde_json::json!({
                    "account":account.id,"priority":priority,"bucket":bucket,"score":score,"busy":busy
                })).collect::<Vec<_>>(),
                "skipped":skipped
            })
        });
        let affinity =
            binding.filter(|_| matches!(operation, Operation::Generate | Operation::WebSocket)).map(|binding| {
                let account = &ranked[0].1.id;
                let previous = routing.bindings.get(binding).map(|pin| pin.account.clone());
                let reason = match previous.as_deref() {
                    None => "new_session",
                    Some(previous) if previous == account => "reused",
                    Some(previous)
                        if ranked
                            .iter()
                            .any(|((priority, ..), account)| account.id == previous && *priority != best) =>
                    {
                        "billing_tier"
                    }
                    Some(_) => "unavailable",
                };
                // Reserve while selection holds the routing lock, before the upstream can accept or stall.
                pin(&mut routing.bindings, binding, account);
                serde_json::json!({"account":account,"previous_account":previous,"reason":reason})
            });
        drop(routing);
        if let Some(diagnostics) = diagnostics {
            trace.event("routing", diagnostics);
        }
        if let Some(affinity) = affinity {
            trace.event("affinity", affinity);
        }
        Ok(ranked.into_iter().map(|(_, account)| account).collect())
    }

    /// A failover reserves its replacement before sending, so overlapping turns see the same choice.
    pub(crate) fn reserve(&self, binding: Option<&str>, account: &Account, trace: &Trace) {
        let Some(binding) = binding else { return };
        let mut routing = self.routing();
        let previous = routing.bindings.get(binding).map(|pin| pin.account.clone());
        pin(&mut routing.bindings, binding, &account.id);
        drop(routing);
        if previous.as_deref() != Some(account.id.as_str()) {
            trace.event(
                "affinity",
                serde_json::json!({"account":account.id,"previous_account":previous,"reason":"failover"}),
            );
        }
    }

    /// Whether a request may still try this account. Each tier allows `routing.max-attempts` accounts, so
    /// subscriptions that all refuse still leave API keys a turn. A later account is checked again, since a concurrent
    /// request may have cooled it down since the ranking. The first is not: it may be a cooling account checked for an
    /// early recovery.
    pub(crate) fn admits(&self, tries: &mut Tries, account: &Account, model: &str, trace: &Trace) -> bool {
        let config = self.config();
        let first = tries.0.is_empty();
        let used = tries.0.entry(account.provider.kind().priority()).or_default();
        if *used >= config.routing.max_attempts {
            trace.event("account_skipped", serde_json::json!({"account":account.id,"reason":"attempt_limit"}));
            return false;
        }
        if !first {
            let routing = self.routing();
            let cooling =
                routing.cooldowns.get(&account.id).and_then(|cooldowns| cooldowns.until(model, Instant::now()));
            let unauthorized = routing.unauthorized.contains_key(&account.id);
            let suspended = routing.suspended.contains_key(&account.id);
            drop(routing);
            if cooling.is_some() || unauthorized || suspended || !routable(&config, account) {
                let reason = if suspended {
                    "suspended"
                } else if unauthorized {
                    "unauthorized"
                } else if cooling.is_some() {
                    "cooldown"
                } else {
                    "disabled"
                };
                trace.event("account_skipped", serde_json::json!({"account":account.id,"reason":reason}));
                return false;
            }
        }
        *used += 1;
        true
    }

    /// Counts a request in flight on the account until the guard is dropped, once its answer has been read or relayed.
    pub(crate) fn busy(&self, account: &Account) -> Busy {
        let count = self.routing().busy.entry(account.id.clone()).or_default().clone();
        count.fetch_add(1, Ordering::Relaxed);
        Busy(count)
    }

    /// The number of the request about to be sent upstream.
    pub(super) fn dispatch(&self, login: u64) -> Dispatch {
        Dispatch {
            login,
            started: Instant::now(),
            sequence: self.dispatches.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1,
        }
    }

    pub(super) fn cool_down(&self, account: &Account, dispatch: Dispatch, model: &str, failure: &Failure) {
        if failure.scope == Scope::Request {
            return;
        }
        let _usage = self.usage.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.loaded(account) {
            return;
        }
        if failure.scope == Scope::Credentials {
            // A refusal to a login the user has since replaced says nothing about the new one.
            if dispatch.login != account.login() {
                tracing::info!(account = %account.id, "ignoring a suspension for a login that has been replaced");
                return;
            }
            // Not a cooldown: it has no end time and no early check, and only a new login lifts it.
            self.routing().suspended.insert(account.id.clone(), dispatch.login);
            tracing::warn!(account = %account.id, "account suspended; it stays out of rotation until its login changes");
            return;
        }
        let after = self.dispatches.load(std::sync::atomic::Ordering::SeqCst);
        let mut routing = self.routing();
        let cooldowns = routing.cooldowns.entry(account.id.clone()).or_default();
        let now = Instant::now();
        if dispatch.login != account.login()
            || (failure.status != 401 && cooldowns.reset.is_some_and(|at| dispatch.started < at))
        {
            return;
        }
        let account_wide = failure.scope == Scope::Account;
        let cooldown = if account_wide {
            &mut cooldowns.account
        } else {
            // Clients choose model names, so the names are bounded. Ended cooldowns go first, at the cost of
            // their backoff history; if still full, evict the soonest-expiring entry.
            if cooldowns.models.len() >= 64 && !cooldowns.models.contains_key(model) {
                let now = Instant::now();
                cooldowns.models.retain(|_, cooldown| cooldown.active(now).is_some());
                if cooldowns.models.len() >= 64
                    && let Some(evict) = cooldowns.models.iter().min_by_key(|(_, c)| c.until).map(|(k, _)| k.clone())
                {
                    cooldowns.models.remove(&evict);
                }
            }
            cooldowns.models.entry(model.into()).or_default()
        };
        if failure.status != 401 && cooldown.stale(dispatch, now) {
            return;
        }
        cooldowns.probed = Some(now);
        // Failures that arrive while a cooldown is running come from requests already in flight, as when parallel
        // subagents all hit the same rate limit, so they share one strike. Reference: CLIProxyAPI
        // quotaCooldownAfterFailure.
        if cooldown.active(now).is_none() {
            // Reference: CLIProxyAPI antigravityTransientNotFoundBackoffIdleReset.
            if failure.status == 404 && cooldown.until.is_some_and(|until| now - until >= NOT_FOUND_IDLE) {
                cooldown.strikes = 0;
            }
            cooldown.recovered = cooldown.recovered.max(cooldown.until);
            cooldown.strikes = cooldown.strikes.saturating_add(1);
        }
        cooldown.after = after;
        // Another cause now holds the account too, which new credentials would not fix.
        cooldown.credentials = None;
        let mut delay = failure.retry_after.unwrap_or_else(|| default_cooldown(failure.status, cooldown.strikes));
        if failure.status == 429 && failure.retry_after.is_some() {
            // A rate limit that resets almost at once still gets a short rest, as in CLIProxyAPI.
            delay = delay.max(MIN_RATE_LIMIT_COOLDOWN);
        }
        // A new failure never shortens a cooldown that is already running.
        let delay = delay.min(MAX_COOLDOWN);
        let until = Instant::now() + delay;
        if cooldown.until.is_none_or(|current| until >= current) {
            cooldown.until = Some(until);
            cooldown.status = failure.status;
            // Model cooldowns never speak for the account, so a model-scoped failure carries nothing here.
            cooldown.plan_limit = if failure.scope == Scope::Account { failure.plan_limit.clone() } else { Vec::new() };
        }
        let scope = if account_wide { "all models" } else { model };
        tracing::info!(account = %account.id, scope, seconds = delay.as_secs(), "account cooling down");
    }

    /// Clears the backoff for this account and model, and keeps the client session on the account. `dispatch` is
    /// the successful request's number from `dispatch()`.
    pub(super) fn succeeded(&self, account: &Account, model: &str, binding: Option<&str>, dispatch: Dispatch) {
        // Before the locks: a request that waits for the terminal while it holds one holds up every other.
        if self.loaded(account) && account.login() == dispatch.login {
            tracing::info!(account = %account.id, model, "account accepted request");
        }
        // A removal takes this lock to write, so the account cannot go away meanwhile.
        let _usage = self.usage.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.loaded(account) || account.login() != dispatch.login {
            return;
        }
        let now = Instant::now();
        let mut routing = self.routing();
        if let Some(cooldowns) = routing.cooldowns.get_mut(&account.id) {
            if cooldowns.reset.is_some_and(|at| dispatch.started < at)
                || cooldowns.account.stale(dispatch, now)
                || cooldowns.models.get(model).is_some_and(|state| state.stale(dispatch, now))
            {
                return;
            }
            cooldowns.account.recover(dispatch, now);
            if let Some(cooldown) = cooldowns.models.get_mut(model) {
                cooldown.recover(dispatch, now);
            }
        }
        // A late success from the old account must not undo a newer selection or failover.
        if let Some(binding) = binding
            && routing.bindings.get(binding).is_some_and(|pin| pin.account == account.id)
        {
            pin(&mut routing.bindings, binding, &account.id);
            if let Some((_, session)) = binding.rsplit_once(':') {
                pin(&mut routing.threads, session, &account.id);
            }
        }
    }

    /// Starts a Codex review on the account its parent thread used last, in whatever model, unless the review's
    /// own session already has one. Reviews spread over the pool look unusual upstream. Reference: CLIProxyAPI
    /// 2f6f2924.
    pub(crate) fn inherit(&self, binding: &str, parent: &str) {
        let mut routing = self.routing();
        if routing.bindings.get(binding).is_some_and(|pin| pin.used.elapsed() < PIN_TTL) {
            return;
        }
        if let Some(account) =
            routing.threads.get(parent).filter(|pin| pin.used.elapsed() < PIN_TTL).map(|pin| pin.account.clone())
        {
            pin(&mut routing.bindings, binding, &account);
        }
    }

    /// Cools the account down when another account may succeed. With `keep`, as when no other account can take the
    /// request, a short server error does not cool it, since that says little about the account and would turn away
    /// every request for a while. Reference: LiteLLM, which never cools down a model's only deployment.
    /// `login` is the account's login when the attempt began, which a suspension is recorded against.
    pub(super) fn failed(
        &self,
        account: &Account,
        dispatch: Dispatch,
        model: &str,
        failure: &Failure,
        error: Error,
        keep: bool,
    ) -> Attempt {
        if !failure.retryable {
            tracing::info!(account = %account.id, model, status = failure.status, "upstream refused the request: {error}");
            return Attempt::Stop(error);
        }
        if keep && transient(failure.status) {
            tracing::warn!(account = %account.id, model, status = failure.status, "{error}; the account stays in use");
        } else {
            tracing::warn!(account = %account.id, model, status = failure.status, "{error}; trying another account");
            self.cool_down(account, dispatch, model, failure);
        }
        Attempt::Next(error)
    }

    /// Keeps an account whose credentials failed authentication out of rotation until its login changes, so later
    /// requests get 401 instead of a fake 429 cooldown and in-flight completions cannot revive it.
    /// Reference: CLIProxyAPI c163bae4.
    pub(super) fn credentials_rejected(&self, account: &Account, login: u64) {
        let _usage = self.usage.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.loaded(account) {
            return;
        }
        if login != account.login() {
            return;
        }
        let mut routing = self.routing();
        routing.unauthorized.insert(account.id.clone(), login);
        routing.cooldowns.remove(&account.id);
        tracing::warn!(account = %account.id, "account credentials rejected; it stays out of rotation until its login changes");
    }

    /// Cools the account down after its credentials could not be loaded or refreshed, until they change.
    pub(super) fn credentials_unavailable(&self, account: &Account, failure: &Failure) {
        let _usage = self.usage.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.loaded(account) {
            return;
        }
        let now = Instant::now();
        let mut routing = self.routing();
        let cooldowns = routing.cooldowns.entry(account.id.clone()).or_default();
        cooldowns.probed = Some(now);
        let cooldown = &mut cooldowns.account;
        if cooldown.active(now).is_none() {
            cooldown.strikes = cooldown.strikes.saturating_add(1);
        }
        cooldown.after = self.dispatches.load(std::sync::atomic::Ordering::SeqCst);
        let delay =
            failure.retry_after.unwrap_or_else(|| default_cooldown(failure.status, cooldown.strikes)).min(MAX_COOLDOWN);
        let until = now + delay;
        // Only mark the cooldown as credential-caused when no unrelated active cooldown is running, so a credential
        // reload can never prematurely clear an active plan limit.
        let credential_only = cooldown.active(now).is_none() || cooldown.credentials.is_some();
        if cooldown.until.is_none_or(|current| until >= current) {
            cooldown.until = Some(until);
            cooldown.status = failure.status;
            if credential_only {
                cooldown.plan_limit = Vec::new();
                cooldown.credentials = Some(account.generation());
            }
        }
        tracing::info!(account = %account.id, scope = "all models", seconds = delay.as_secs(), "account cooling down");
    }

    /// A token the upstream rejected where it could not be refreshed at once, as after output began or within a
    /// WebSocket turn. The account's next request refreshes it, so the account does not cool down. Returns false
    /// when the credentials cannot be refreshed. Reference: CLIProxyAPI feb63984.
    pub(crate) fn token_rejected(&self, account: &Account, status: u16) -> bool {
        if status != 401 || !account.reject_current() {
            return false;
        }
        tracing::warn!(account = %account.id, "upstream rejected the token; the next request refreshes it");
        true
    }

    /// An error after output began. The client keeps what it received, so the request is not tried elsewhere, but
    /// later requests avoid the account as after any other failure. Reference: CLIProxyAPI wrapStreamResult.
    pub(super) fn failed_late(
        &self,
        account: &Account,
        dispatch: Dispatch,
        model: &str,
        refusal: Refusal,
        alone: bool,
    ) -> Error {
        let failure = account.provider.classify(refusal.status, &refusal.headers, &refusal.body);
        let error =
            Error::Upstream { status: failure.status, message: refusal.message, retry_after: failure.retry_after };
        if self.token_rejected(account, refusal.status) {
            return error;
        }
        if failure.retryable && !(alone && transient(failure.status)) {
            tracing::warn!(account = %account.id, model, status = failure.status, "{error} after output began");
            self.cool_down(account, dispatch, model, &failure);
        }
        error
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_preserves_concurrent_failures_but_rejects_earlier_ones() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let sent = |sequence| Dispatch { login: 1, sequence, started: at(sequence) };
        let mut hold = Cooldown { until: Some(at(5)), after: 2, ..Default::default() };
        hold.recover(sent(7), at(8));
        assert!(hold.stale(sent(1), at(9)));
        assert!(!hold.stale(sent(6), at(9)));
        hold.until = Some(at(20));
        hold.recover(sent(10), at(11));
        assert!(hold.stale(sent(9), at(12)));
        assert!(!hold.stale(sent(11), at(12)));
    }

    #[test]
    fn the_wait_rounds_up_once_and_never_shows_a_wrong_hour() {
        let text = |seconds: f64| resets_in(Duration::from_secs_f64(seconds));
        assert_eq!(text(0.0), " (resets in 0s)");
        assert_eq!(text(0.4), " (resets in 1s)");
        assert_eq!(text(59.0), " (resets in 59s)");
        assert_eq!(text(60.0), " (resets in 1m)");
        assert_eq!(text(61.0), " (resets in 2m)");
        assert_eq!(text(3540.0), " (resets in 59m)");
        assert_eq!(text(3541.0), " (resets in 1h00m)");
        assert_eq!(text(3600.0), " (resets in 1h00m)");
        assert_eq!(text(3601.0), " (resets in 1h01m)");
        // Hours and minutes come from one rounded total, so these do not read as an hour early.
        assert_eq!(text(7170.0), " (resets in 2h00m)");
        assert_eq!(text(10_799.0), " (resets in 3h00m)");
        assert_eq!(text(8220.0), " (resets in 2h17m)");
    }
}
