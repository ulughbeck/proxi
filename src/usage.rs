//! What each subscription has used of its limits, and how a new session ranks accounts by it.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::Strategy;

/// The subscription account whose read-only quota response is retained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaSource {
    Claude,
    Codex,
}

/// Vendor quota data kept for read-only management endpoints.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaReport {
    pub usage: serde_json::Value,
    pub credits: Option<serde_json::Value>,
}

/// One usage limit, such as a five-hour or weekly window.
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    /// Fraction used, from 0 to 1. Above 1 means paid extra usage.
    pub used: f64,
    pub length: Duration,
    pub resets_at: DateTime<Utc>,
}

impl Window {
    pub(crate) fn label(&self) -> String {
        // Both vendors call their five-hour window a session.
        match self.length.as_secs() {
            seconds if seconds >= 6 * 86_400 => "week".to_string(),
            seconds if seconds >= 86_400 => format!("{}d", seconds / 86_400),
            18_000 => "session".to_string(),
            seconds => format!("{}h", seconds.div_ceil(3600)),
        }
    }

    /// The weekly window, as opposed to the five-hour session.
    pub(crate) fn weekly(&self) -> bool {
        self.length.as_secs() >= 6 * 86_400
    }

    pub(crate) fn remaining_percent(&self) -> f64 {
        // Match the whole percentages shown by `doctor`, including halfway rounding.
        ((1.0 - self.used) * 100.0).max(0.0).round_ties_even()
    }
}

/// Which limits a banked reset refreshes, as the vendor labels the grant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResetKind {
    /// The vendor does not say, so the reset may refresh any shared limit.
    #[default]
    Any,
    Weekly,
    Session,
    Full,
    /// Gives back a model's weekly limit. The shared windows stay as they are.
    ModelWeekly,
}

impl ResetKind {
    /// Whether the reset refreshes every shared limit that is used up, given which of the two are.
    pub(crate) fn clears(self, session: bool, week: bool) -> bool {
        match self {
            Self::Any | Self::Full => true,
            Self::Weekly => !session,
            Self::Session => !week,
            Self::ModelWeekly => false,
        }
    }

    /// Whether the reset refreshes at least one of the shared limits that are marked.
    pub(crate) fn refreshes(self, session: bool, week: bool) -> bool {
        match self {
            Self::Any | Self::Full => session || week,
            Self::Weekly => week,
            Self::Session => session,
            Self::ModelWeekly => false,
        }
    }

    /// Whether the reset refreshes more than one kind of limit, so a narrower one is spent first.
    pub(crate) fn broad(self) -> bool {
        matches!(self, Self::Any | Self::Full)
    }
}

/// A saved reset the user, or proxi, can spend at any time.
#[derive(Debug, Clone, PartialEq)]
pub struct BankedReset {
    pub id: String,
    /// `None` when the upstream gives no end date.
    pub expires_at: Option<DateTime<Utc>>,
    pub kind: ResetKind,
    /// Whether the upstream lets it be spent now and it would refresh something.
    pub usable: bool,
}

impl BankedReset {
    pub fn new(id: String, expires_at: Option<DateTime<Utc>>) -> Self {
        Self { id, expires_at, kind: ResetKind::Any, usable: true }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    pub windows: Vec<Window>,
    /// Raw vendor quota data from polling, separate from routing windows.
    pub report: Option<QuotaReport>,
    /// The upstream says a limit is reached now.
    pub limited: bool,
    /// In the order they should be spent.
    pub resets: Vec<BankedReset>,
    /// When the upstream last listed the banked resets, for a provider that can keep the list between readings.
    pub resets_read: Option<DateTime<Utc>>,
    /// How many banked resets would refresh a window now. `None` when the upstream does not say.
    pub redeemable: Option<usize>,
    /// When the upstream last reported the windows, with a response or from its usage endpoint.
    pub observed: Option<DateTime<Utc>>,
    /// When proxi last read the usage endpoint.
    pub polled: Option<DateTime<Utc>>,
    /// How long the upstream asks usage polling to wait after that read.
    pub retry_after: Option<Duration>,
}

impl Usage {
    pub(crate) fn poll_retry_after(&self, now: DateTime<Utc>) -> Option<Duration> {
        let elapsed = (now - self.polled?).to_std().unwrap_or_default();
        self.retry_after?.checked_sub(elapsed).filter(|wait| !wait.is_zero())
    }

    /// Windows that have not reset yet. One past its reset time is full again.
    pub fn current(&self, now: DateTime<Utc>) -> impl Iterator<Item = &Window> {
        self.windows.iter().filter(move |window| window.resets_at > now)
    }

    /// The most-used window's fraction.
    pub fn fullest(&self, now: DateTime<Utc>) -> f64 {
        self.current(now).map(|window| window.used).fold(0.0, f64::max)
    }

    /// A limit is used up and has not reset yet.
    pub fn exhausted(&self, now: DateTime<Utc>) -> bool {
        self.fullest(now) >= 1.0 || (self.limited && self.current(now).next().is_some())
    }

    /// When the used-up limits reset. The upstream's own flag does not say which window it means, so it counts
    /// for every window only when none reads as full.
    pub fn exhausted_until(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let full = self.current(now).filter(|window| window.used >= 1.0).map(|window| window.resets_at).max();
        full.or_else(|| self.limited.then(|| self.current(now).map(|window| window.resets_at).max()).flatten())
    }

    /// Which shared limits are full now, as `(session, week)`. When only the upstream's own flag says a limit is
    /// reached, it does not say which, so both count.
    pub(crate) fn full_scopes(&self, now: DateTime<Utc>) -> (bool, bool) {
        match self.scopes_at(now, 1.0) {
            (false, false) if self.limited => (true, true),
            scopes => scopes,
        }
    }

    /// Which shared limits are used at least this far now, as `(session, week)`.
    pub(crate) fn scopes_at(&self, now: DateTime<Utc>, used: f64) -> (bool, bool) {
        let reaches = |week: bool| self.current(now).any(|window| window.used >= used && window.weekly() == week);
        (reaches(false), reaches(true))
    }

    /// Which shared limits have any non-zero usage now, as `(session, week)`.
    pub(crate) fn nonzero_scopes(&self, now: DateTime<Utc>) -> (bool, bool) {
        let used = |week: bool| self.current(now).any(|window| window.used > 0.0 && window.weekly() == week);
        (used(false), used(true))
    }

    /// Forgets the limits a spent reset refreshed and keeps the others. A reset that gives back one model's weekly
    /// limit refreshes none of these windows. A reset the vendor does not label may have refreshed only one window,
    /// so it forgets none: the next reading says which. The flag that a limit is reached stays unless every limit is
    /// refreshed, since it does not say which one it means.
    pub(crate) fn refresh(&mut self, kind: ResetKind) {
        match kind {
            ResetKind::Full => {
                self.windows.clear();
                self.limited = false;
            }
            ResetKind::Weekly => self.windows.retain(|window| !window.weekly()),
            ResetKind::Session => self.windows.retain(Window::weekly),
            ResetKind::Any | ResetKind::ModelWeekly => {}
        }
    }

    /// Takes the windows from a newer reading, such as response headers, and keeps what only polling reports.
    pub fn observe(&mut self, newer: Usage) {
        self.windows = newer.windows;
        self.limited = newer.limited;
        self.observed = newer.observed;
    }

    pub fn summary(&self, now: DateTime<Utc>) -> String {
        [self.limits(now), self.banked()].into_iter().flatten().collect::<Vec<_>>().join(" · ")
    }

    /// Each current window's remaining share and reset, shortest window first, as in
    /// `session: 98% left (resets 15:09) · week: 74% left (resets Oct 31)`.
    pub fn limits(&self, now: DateTime<Utc>) -> Option<String> {
        let mut windows = self.current(now).collect::<Vec<_>>();
        windows.sort_by_key(|window| window.length);
        let parts = windows
            .into_iter()
            .map(|window| {
                let name = window.label();
                let reset = window.resets_at.with_timezone(&chrono::Local);
                let when = if window.resets_at - now < chrono::Duration::hours(20) {
                    reset.format("%H:%M").to_string()
                } else {
                    reset.format("%b %-d").to_string()
                };
                format!("{name}: {:.0}% left (resets {when})", window.remaining_percent())
            })
            .collect::<Vec<_>>();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// How many resets are banked, and when the first expires.
    pub fn banked(&self) -> Option<String> {
        let mut text = match self.resets.len() {
            0 => return None,
            1 => "1 banked reset".to_string(),
            count => format!("{count} banked resets"),
        };
        if let Some(at) = self.resets.iter().filter_map(|reset| reset.expires_at).min() {
            let next = if self.resets.len() == 1 { "" } else { "next " };
            text += &format!(" ({next}expires {})", at.with_timezone(&chrono::Local).format("%b %-d"));
        }
        Some(text)
    }
}

/// How strongly a new session should prefer this account: higher first. `weight` is the account's relative
/// capacity. An account without a reading counts as unused, so it gets used and its usage is learned.
pub fn score(strategy: Strategy, usage: Option<&Usage>, weight: f64, pacing: bool, now: DateTime<Utc>) -> f64 {
    match (strategy, usage.filter(|usage| usage.observed.is_some())) {
        // These ignore usage, so an account without a reading ranks like any other.
        (Strategy::RoundRobin | Strategy::FillFirst, _) => 0.0,
        (Strategy::Balanced, None) => weight,
        (Strategy::Balanced, Some(usage)) => (1.0 - usage.fullest(now)).max(0.0) * weight * pace(usage, pacing, now),
        // Normalize each window's remaining capacity by the remaining share of its duration. The geometric mean
        // lets every active window affect rank without letting one time scale drown out the others.
        (Strategy::UseExpiring, Some(usage)) => {
            let capacity_per_window = usage.current(now).map(|window| {
                let length_hours = (window.length.as_secs_f64() / 3600.0).max(0.25);
                let remaining_hours = ((window.resets_at - now).num_seconds() as f64 / 3600.0).max(0.25);
                let remaining_time = remaining_hours / length_hours;
                (1.0 - window.used).max(0.0) / remaining_time
            });
            let (log_sum, count) = capacity_per_window.fold((0.0, 0usize), |(sum, count), capacity| {
                if capacity == 0.0 { (f64::NEG_INFINITY, count + 1) } else { (sum + capacity.ln(), count + 1) }
            });
            if count == 0 {
                weight
            } else if log_sum.is_infinite() {
                0.0
            } else {
                (log_sum / count as f64).exp() * weight * pace(usage, pacing, now)
            }
        }
        // As if every window had a fresh full share remaining.
        (Strategy::UseExpiring, None) => weight,
    }
}

/// Below 1 when the longest window is used faster than its time passes, so it would run out before it resets.
fn pace(usage: &Usage, pacing: bool, now: DateTime<Utc>) -> f64 {
    if !pacing {
        return 1.0;
    }
    let Some(window) = usage.current(now).max_by_key(|window| window.length) else { return 1.0 };
    let length = window.length.as_secs_f64();
    if length <= 0.0 {
        return 1.0;
    }
    let remaining_time = ((window.resets_at - now).num_seconds() as f64 / length).clamp(0.01, 1.0);
    let remaining_capacity = (1.0 - window.used).max(0.0);
    (remaining_capacity / remaining_time).clamp(0.1, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(windows: &[(f64, u64, i64)]) -> Usage {
        let now = Utc::now();
        Usage {
            windows: windows
                .iter()
                .map(|(used, hours, resets_in_minutes)| Window {
                    used: *used,
                    length: Duration::from_secs(hours * 3600),
                    resets_at: now + chrono::Duration::minutes(*resets_in_minutes),
                })
                .collect(),
            observed: Some(now),
            ..Usage::default()
        }
    }

    #[test]
    fn capacity_that_resets_soon_is_used_first() {
        let now = Utc::now();
        // Half of a five-hour window resetting in 40 minutes beats a nearly unused one resetting in four hours.
        let soon = usage(&[(0.5, 5, 40), (0.3, 168, 4 * 24 * 60)]);
        let later = usage(&[(0.1, 5, 240), (0.3, 168, 4 * 24 * 60)]);
        let rank = |usage: &Usage| score(Strategy::UseExpiring, Some(usage), 1.0, true, now);
        assert!(rank(&soon) > rank(&later));
        // A week used faster than it passes ranks lower.
        let ahead = usage(&[(0.5, 5, 40), (0.9, 168, 4 * 24 * 60)]);
        assert!(rank(&ahead) < rank(&soon));
        // Balanced prefers the most room, and weight counts plan size.
        let balanced = |usage: &Usage, weight| score(Strategy::Balanced, Some(usage), weight, false, now);
        assert!(balanced(&later, 1.0) > balanced(&soon, 1.0));
        assert!(balanced(&soon, 4.0) > balanced(&later, 1.0));
    }

    #[test]
    fn use_expiring_accounts_for_weekly_capacity_alongside_session_capacity() {
        let now = Utc::now();
        // The first account has more session capacity expiring soon, but little weekly room. The second has more
        // capacity across both windows and should take the session despite its later five-hour reset.
        let weekly_tight = usage(&[(0.5, 5, 60), (0.8, 168, 5 * 24 * 60)]);
        let weekly_room = usage(&[(0.1, 5, 4 * 60), (0.1, 168, 5 * 24 * 60)]);
        let rank = |usage: &Usage| score(Strategy::UseExpiring, Some(usage), 1.0, false, now);
        assert!(rank(&weekly_room) > rank(&weekly_tight));

        // Account weight still scales the combined capacity score.
        assert!(
            score(Strategy::UseExpiring, Some(&weekly_tight), 2.0, false, now)
                > score(Strategy::UseExpiring, Some(&weekly_tight), 1.0, false, now)
        );
    }

    #[test]
    fn use_expiring_normalizes_window_lengths_and_matches_fresh_baseline() {
        let now = Utc::now();
        let five_hour = usage(&[(0.2, 5, 240)]);
        let weekly = usage(&[(0.2, 168, 8_064)]);
        let rank = |usage: &Usage| score(Strategy::UseExpiring, Some(usage), 1.0, false, now);
        assert!((rank(&five_hour) - rank(&weekly)).abs() < 1e-4);

        let fresh = usage(&[(0.0, 5, 300), (0.0, 168, 10_080)]);
        assert!((rank(&fresh) - score(Strategy::UseExpiring, None, 1.0, false, now)).abs() < 1e-4);
    }

    #[test]
    fn round_robin_ranks_accounts_alike_with_or_without_a_reading() {
        let now = Utc::now();
        let observed = usage(&[(0.1, 5, 240)]);
        for strategy in [Strategy::RoundRobin, Strategy::FillFirst] {
            assert_eq!(score(strategy, None, 1.0, true, now), score(strategy, Some(&observed), 1.0, true, now));
        }
    }

    #[test]
    fn use_expiring_without_a_reading_or_current_windows_uses_fresh_capacity() {
        let now = Utc::now();
        let expired = usage(&[(1.0, 5, -1)]);
        assert_eq!(score(Strategy::UseExpiring, None, 2.0, true, now), 2.0);
        assert_eq!(score(Strategy::UseExpiring, Some(&expired), 2.0, true, now), 2.0);
    }

    #[test]
    fn a_window_past_its_reset_counts_as_unused() {
        let now = Utc::now();
        let expired = usage(&[(1.0, 5, -1)]);
        assert!(!expired.exhausted(now));
        assert_eq!(expired.fullest(now), 0.0);
        let full = usage(&[(1.0, 5, 30)]);
        assert!(full.exhausted(now));
        assert!(full.exhausted_until(now).is_some());
    }

    #[test]
    fn a_limit_flag_waits_for_the_full_window_only() {
        let now = Utc::now();
        let reset = |usage: &Usage| (usage.exhausted_until(now).unwrap() - now).num_minutes();
        // The session is used up and the week is not, so the wait ends with the session.
        let session = Usage { limited: true, ..usage(&[(1.0, 5, 120), (0.4, 168, 5 * 24 * 60)]) };
        assert!((119..=120).contains(&reset(&session)));
        // A flag with no full window cannot name its limit, so the longest wait applies.
        let unnamed = Usage { limited: true, ..usage(&[(0.9, 5, 120), (0.4, 168, 5 * 24 * 60)]) };
        assert!(reset(&unnamed) > 120);
    }

    #[test]
    fn response_observations_keep_poll_only_quota_reports() {
        let report = QuotaReport { usage: serde_json::json!({"vendor":"quota"}), credits: None };
        let mut polled = Usage { report: Some(report.clone()), ..Usage::default() };
        polled.observe(Usage::default());
        assert_eq!(polled.report, Some(report));
    }
}
