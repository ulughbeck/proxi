//! Measured subscription capacity and estimates based on recent quota readings.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

const HOUR: i64 = 3_600_000;
pub(crate) const HISTORY: i64 = 7 * 24 * HOUR;
/// The longest span a burn rate averages over.
pub(crate) const LONGEST_BURN: i64 = 24 * HOUR;
const MAX_AGE: i64 = 20 * 60_000;
/// Some vendors report the time left rather than the reset time, so readings of one window differ by this much
/// at most.
const RESET_DRIFT: i64 = 10 * 60_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Window {
    pub used: f64,
    pub length_seconds: u64,
    pub resets_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sample {
    pub account: String,
    pub provider: String,
    pub at: i64,
    pub windows: Vec<Window>,
}

impl Sample {
    pub fn from_usage(account: &str, provider: &str, usage: &crate::usage::Usage) -> Option<Self> {
        let at = usage.observed?.timestamp_millis();
        if usage
            .windows
            .iter()
            .any(|window| !window.used.is_finite() || window.used < 0.0 || window.length.as_secs() == 0)
        {
            return None;
        }
        Some(Self {
            account: account.into(),
            provider: provider.into(),
            at,
            windows: usage
                .windows
                .iter()
                .map(|window| Window {
                    used: window.used,
                    length_seconds: window.length.as_secs(),
                    resets_at: window.resets_at.timestamp_millis(),
                })
                .collect(),
        })
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Period {
    Week,
    Session,
}

impl Period {
    fn window(self, sample: &Sample) -> Option<&Window> {
        sample
            .windows
            .iter()
            .filter(|window| {
                window.used.is_finite()
                    && window.used >= 0.0
                    && window.resets_at > sample.at
                    && match self {
                        Self::Week => window.length_seconds >= 6 * 86_400,
                        Self::Session => window.length_seconds == 18_000,
                    }
            })
            .max_by_key(|window| window.length_seconds)
    }
}

pub(crate) struct Account {
    pub id: String,
    /// What a person knows the account by, such as its email.
    pub name: String,
    pub provider: String,
    pub label: String,
    pub weight: f64,
    pub current: Option<Sample>,
}

#[derive(Serialize)]
pub(crate) struct Point {
    at: i64,
    remaining: Option<f64>,
}

/// One account's share of a pool, as a percentage of its own quota whatever its weight.
#[derive(Serialize)]
pub(crate) struct Member {
    id: String,
    name: String,
    remaining: Option<f64>,
    resets_at: Option<i64>,
}

#[derive(Serialize)]
pub(crate) struct Group {
    provider: String,
    label: String,
    accounts: Vec<Member>,
    missing_accounts: usize,
    capacity: f64,
    remaining: Option<f64>,
    burn_per_hour: Option<f64>,
    next_reset: Option<i64>,
    empty_at: Option<i64>,
    recorded: Vec<Point>,
    projected: Vec<Point>,
}

/// A quota window that reset before now, with the last usage read before its reset.
#[derive(Serialize)]
pub(crate) struct Ended {
    account: String,
    length_seconds: u64,
    resets_at: i64,
    used: f64,
}

#[derive(Serialize)]
pub(crate) struct History {
    pub available: bool,
    /// The oldest stored reading, so a client knows whether an earlier range has data.
    pub earliest: Option<i64>,
    generated_at: i64,
    from: i64,
    hours: u32,
    groups: Vec<Group>,
    ended: Vec<Ended>,
}

/// Recorded readings start at `from`. The forecast always covers the next week.
pub(crate) fn history(
    accounts: &[Account],
    samples: &[Sample],
    period: Period,
    hours: u32,
    from: i64,
    now: i64,
) -> History {
    let to = now + HISTORY;
    let mut by_account = HashMap::<(&str, &str), Vec<&Sample>>::new();
    for sample in samples {
        by_account.entry((sample.account.as_str(), sample.provider.as_str())).or_default().push(sample);
    }
    let mut providers = BTreeMap::<&str, Vec<&Account>>::new();
    for account in accounts {
        providers.entry(&account.provider).or_default().push(account);
    }
    let groups = providers
        .into_iter()
        .map(|(provider, accounts)| {
            let capacity = accounts.iter().map(|account| 100.0 * account.weight).sum();
            let current = accounts
                .iter()
                .map(|account| {
                    let sample = account.current.as_ref()?;
                    let window = period.window(sample)?;
                    (sample.at <= now && now - sample.at <= MAX_AGE && window.resets_at > now).then_some(window)
                })
                .collect::<Vec<_>>();
            let missing_accounts = current.iter().filter(|window| window.is_none()).count();
            let remaining = current
                .iter()
                .zip(&accounts)
                .map(|(window, account)| window.map(|window| left(window.used, account.weight)))
                .sum::<Option<f64>>();
            let rates = accounts
                .iter()
                .zip(&current)
                .map(|(account, window)| {
                    (*window)?;
                    let account_samples = by_account
                        .get(&(account.id.as_str(), account.provider.as_str()))
                        .map_or(&[][..], Vec::as_slice);
                    burn(account, account_samples, period, hours, now)
                })
                .collect::<Vec<_>>();
            let burn_per_hour = rates.iter().copied().sum::<Option<f64>>();
            let next_reset = current.iter().flatten().map(|window| window.resets_at).min();
            let projected =
                if burn_per_hour.is_some() { project(&accounts, &current, &rates, now, to) } else { Vec::new() };
            let empty_at = projected
                .iter()
                .find(|point| point.remaining.is_some_and(|left| left <= 0.000_001))
                .map(|point| point.at);
            Group {
                provider: provider.into(),
                label: accounts[0].label.clone(),
                accounts: accounts
                    .iter()
                    .zip(&current)
                    .map(|(account, window)| Member {
                        id: account.id.clone(),
                        name: account.name.clone(),
                        remaining: window.map(|window| left(window.used, 1.0)),
                        resets_at: window.map(|window| window.resets_at),
                    })
                    .collect(),
                missing_accounts,
                capacity,
                remaining,
                burn_per_hour,
                next_reset,
                empty_at,
                recorded: recorded(&accounts, &by_account, period, from, now),
                projected,
            }
        })
        .collect();
    let ended = ended(samples, period, from, now);
    History { available: true, earliest: None, generated_at: now, from, hours, groups, ended }
}

fn ended(samples: &[Sample], period: Period, from: i64, now: i64) -> Vec<Ended> {
    let mut readings =
        samples.iter().filter_map(|sample| period.window(sample).map(|window| (sample, window))).collect::<Vec<_>>();
    readings.sort_by(|(a, x), (b, y)| {
        a.account
            .cmp(&b.account)
            .then(a.provider.cmp(&b.provider))
            .then(x.resets_at.cmp(&y.resets_at))
            .then(a.at.cmp(&b.at))
    });
    // Group readings of the same window before filtering by `(from, now]` so a newer reading that moves the reset
    // time across `now` or `from` decides whether the window ended, and chained small drifts stay in one group.
    let mut ended = Vec::<(Ended, &str, i64, i64)>::new();
    for (sample, window) in readings {
        if let Some((last, provider, last_at, max_reset)) = ended.last_mut()
            && last.account == sample.account
            && *provider == sample.provider.as_str()
            && window.resets_at - *max_reset <= RESET_DRIFT
        {
            *max_reset = (*max_reset).max(window.resets_at);
            if sample.at >= *last_at {
                last.resets_at = window.resets_at;
                last.used = window.used;
                *last_at = sample.at;
            }
            continue;
        }
        ended.push((
            Ended {
                account: sample.account.clone(),
                length_seconds: window.length_seconds,
                resets_at: window.resets_at,
                used: window.used,
            },
            sample.provider.as_str(),
            sample.at,
            window.resets_at,
        ));
    }
    ended
        .into_iter()
        .map(|(entry, _, _, _)| entry)
        .filter(|entry| entry.resets_at > from && entry.resets_at <= now)
        .collect()
}

fn left(used: f64, weight: f64) -> f64 {
    (1.0 - used).clamp(0.0, 1.0) * 100.0 * weight
}

/// The average use per hour. Windows that reset meanwhile count too: measuring only the current window would turn the
/// first busy minutes after a reset into the rate of the whole week.
fn burn(account: &Account, samples: &[&Sample], period: Period, hours: u32, now: i64) -> Option<f64> {
    let current = account.current.as_ref()?;
    let mut readings = samples
        .iter()
        .copied()
        .chain(std::iter::once(current))
        .filter(|sample| sample.at >= now - i64::from(hours) * HOUR && sample.at <= current.at)
        .filter_map(|sample| period.window(sample).map(|window| (sample.at, window)))
        .collect::<Vec<_>>();
    readings.sort_by_key(|(at, _)| *at);
    readings.dedup_by_key(|(at, _)| *at);
    let mut start = readings.first()?.0;
    let mut used = 0.0;
    for pair in readings.windows(2) {
        let [(_, before), (at, after)] = pair else { continue };
        if (after.resets_at - before.resets_at).abs() > RESET_DRIFT
            && (before.resets_at <= *at || after.used < before.used)
        {
            // A new window: everything it has used came after its start.
            used += after.used;
        } else if after.used + 0.000_001 < before.used {
            // A refund within one window hides what was used before it, so the measurement starts again here.
            start = *at;
            used = 0.0;
        } else {
            used += (after.used - before.used).max(0.0);
        }
    }
    let elapsed = current.at - start;
    (elapsed >= 60_000).then(|| used * 100.0 * account.weight / (elapsed as f64 / HOUR as f64))
}

fn recorded(
    accounts: &[&Account],
    by_account: &HashMap<(&str, &str), Vec<&Sample>>,
    period: Period,
    from: i64,
    now: i64,
) -> Vec<Point> {
    let mut readings = accounts
        .iter()
        .flat_map(|account| {
            by_account
                .get(&(account.id.as_str(), account.provider.as_str()))
                .into_iter()
                .flatten()
                .copied()
                .chain(account.current.as_ref())
        })
        .filter(|sample| sample.at >= from - MAX_AGE && sample.at <= now)
        .collect::<Vec<_>>();
    readings.sort_by_key(|sample| sample.at);
    let mut latest = HashMap::<&str, &Sample>::new();
    let mut points = Vec::<Point>::new();
    let mut previous = None;
    let push = |points: &mut Vec<Point>, point: Point| {
        if let Some(last) = points.last_mut()
            && last.at / (15 * 60_000) == point.at / (15 * 60_000)
            && last.remaining.is_some() == point.remaining.is_some()
        {
            *last = point;
        } else {
            points.push(point);
        }
    };
    for sample in readings {
        latest.insert(&sample.account, sample);
        if sample.at < from {
            continue;
        }
        if let Some(last) = previous
            && sample.at - last > MAX_AGE
        {
            push(&mut points, Point { at: last + MAX_AGE, remaining: None });
        }
        let remaining = accounts
            .iter()
            .map(|account| {
                let reading = latest.get(account.id.as_str())?;
                let window = period.window(reading)?;
                (sample.at - reading.at <= MAX_AGE && window.resets_at > sample.at)
                    .then(|| left(window.used, account.weight))
            })
            .sum::<Option<f64>>();
        push(&mut points, Point { at: sample.at, remaining });
        previous = Some(sample.at);
    }
    if let Some(last) = points.last()
        && now - last.at > MAX_AGE
    {
        points.push(Point { at: last.at + MAX_AGE, remaining: None });
    }
    points
}

fn project(accounts: &[&Account], windows: &[Option<&Window>], rates: &[Option<f64>], now: i64, to: i64) -> Vec<Point> {
    let Some(windows) = windows.iter().copied().collect::<Option<Vec<_>>>() else { return Vec::new() };
    let Some(rates) = rates.iter().copied().collect::<Option<Vec<_>>>() else { return Vec::new() };
    let total_rate = rates.iter().sum::<f64>();
    let capacities = accounts.iter().map(|account| 100.0 * account.weight).collect::<Vec<_>>();
    let mut levels =
        accounts.iter().zip(&windows).map(|(account, window)| left(window.used, account.weight)).collect::<Vec<_>>();
    let mut resets = windows
        .iter()
        .enumerate()
        .filter(|(_, window)| window.resets_at <= to)
        .map(|(index, window)| (window.resets_at, index))
        .collect::<Vec<_>>();
    resets.sort_unstable();
    let mut reset = 0;
    let mut at = now;
    let mut points = vec![Point { at, remaining: Some(levels.iter().sum()) }];
    let mut allocation = vec![0.0; levels.len()];
    while at < to {
        let active_rate =
            rates.iter().zip(&levels).filter(|(_, left)| **left > 0.000_001).map(|(rate, _)| rate).sum::<f64>();
        let active_capacity = capacities
            .iter()
            .zip(&levels)
            .filter(|(_, left)| **left > 0.000_001)
            .map(|(capacity, _)| capacity)
            .sum::<f64>();
        // Keep the measured total burn when an account empties. This estimates the pool, rather than assuming
        // that requests stop instead of moving to another account. It does not simulate the routing strategy.
        for (index, left) in levels.iter().enumerate() {
            allocation[index] = if *left <= 0.000_001 {
                0.0
            } else if active_rate > 0.0 {
                rates[index] / active_rate * total_rate
            } else if active_capacity > 0.0 {
                capacities[index] / active_capacity * total_rate
            } else {
                0.0
            };
        }
        let next_reset = resets.get(reset).map_or(to, |(at, _)| *at);
        let mut next = (now + ((at - now) / HOUR + 1) * HOUR).min(next_reset).min(to);
        for (level, rate) in levels.iter().zip(&allocation) {
            if *rate > 0.0 {
                next = next.min(at.saturating_add((*level / rate * HOUR as f64).ceil().max(1.0) as i64));
            }
        }
        let elapsed = (next - at) as f64 / HOUR as f64;
        for (level, rate) in levels.iter_mut().zip(&allocation) {
            *level = (*level - rate * elapsed).max(0.0);
        }
        at = next;
        if resets.get(reset).is_some_and(|(reset_at, _)| *reset_at == at) {
            points.push(Point { at: at - 1, remaining: Some(levels.iter().sum()) });
            while let Some((reset_at, index)) = resets.get(reset)
                && *reset_at == at
            {
                levels[*index] = capacities[*index];
                reset += 1;
            }
        }
        points.push(Point { at, remaining: Some(levels.iter().sum()) });
    }
    points
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    fn sample(account: &str, at: i64, used: f64, reset: i64) -> Sample {
        Sample {
            account: account.into(),
            provider: "claude".into(),
            at,
            windows: vec![Window { used, length_seconds: 604_800, resets_at: reset }],
        }
    }

    fn account(id: &str, weight: f64, used: f64, reset: i64) -> Account {
        Account {
            id: id.into(),
            name: id.into(),
            provider: "claude".into(),
            label: "Claude".into(),
            weight,
            current: Some(sample(id, NOW, used, reset)),
        }
    }

    #[test]
    fn weighted_pool_projects_consumption_and_only_the_reported_resets() {
        let accounts = [account("one", 1.0, 0.5, NOW + 3 * HOUR), account("two", 2.0, 0.75, NOW + 6 * HOUR)];
        let samples = [sample("one", NOW - HOUR, 0.4, NOW + 3 * HOUR), sample("two", NOW - HOUR, 0.65, NOW + 6 * HOUR)];
        let report = history(&accounts, &samples, Period::Week, 3, NOW - HISTORY, NOW);
        let group = &report.groups[0];
        assert_eq!(group.capacity, 300.0);
        assert_eq!(group.remaining, Some(100.0));
        assert!((group.burn_per_hour.unwrap() - 30.0).abs() < 0.000_001);
        assert_eq!(group.next_reset, Some(NOW + 3 * HOUR));
        assert!(group.empty_at.is_some_and(|at| (at - (NOW + 13 * HOUR)).abs() <= 1));
        let before = group.projected.iter().find(|point| point.at == NOW + 3 * HOUR - 1).unwrap().remaining.unwrap();
        let after = group.projected.iter().find(|point| point.at == NOW + 3 * HOUR).unwrap().remaining.unwrap();
        assert!((after - before - 90.0).abs() < 0.000_01);
        assert!(group.projected.last().unwrap().remaining.unwrap().abs() < 0.000_001);
        assert!(group.projected.iter().all(|point| (0.0..=300.0).contains(&point.remaining.unwrap())));
    }

    #[test]
    fn new_or_stale_readings_do_not_invent_history_or_burn_rates() {
        let mut accounts = [account("one", 1.0, 0.5, NOW + HOUR)];
        let report = history(&accounts, &[], Period::Week, 3, NOW - HISTORY, NOW);
        assert_eq!(report.groups[0].remaining, Some(50.0));
        assert_eq!(report.groups[0].recorded.len(), 1);
        assert!(report.groups[0].burn_per_hour.is_none());
        assert!(report.groups[0].projected.is_empty());
        accounts[0].current.as_mut().unwrap().at = NOW - MAX_AGE - 1;
        let report = history(&accounts, &[], Period::Week, 3, NOW - HISTORY, NOW);
        assert!(report.groups[0].remaining.is_none());
        assert_eq!(report.groups[0].missing_accounts, 1);
        assert!(report.groups[0].projected.is_empty());
    }

    #[test]
    fn a_reset_or_refund_is_not_counted_as_consumption() {
        let accounts = [account("one", 1.0, 0.3, NOW + 3 * HOUR)];
        let samples =
            [sample("one", NOW - 2 * HOUR, 0.6, NOW + 3 * HOUR), sample("one", NOW - HOUR, 0.2, NOW + 3 * HOUR)];
        let report = history(&accounts, &samples, Period::Week, 3, NOW - HISTORY, NOW);
        assert!((report.groups[0].burn_per_hour.unwrap() - 10.0).abs() < 0.000_001);
        // A reset time computed from the time left moves by a little between readings of one window.
        let drifting = [sample("one", NOW - HOUR, 0.2, NOW + 3 * HOUR + 900)];
        let report = history(&accounts, &drifting, Period::Week, 3, NOW - HISTORY, NOW);
        assert!((report.groups[0].burn_per_hour.unwrap() - 10.0).abs() < 0.000_001);
    }

    #[test]
    fn burn_rates_average_over_resets_instead_of_starting_again_after_them() {
        let accounts = [account("one", 1.0, 0.02, NOW + 7 * 24 * HOUR)];
        // Ten hours used 40%, then a new window opened and used 2% in its first minutes.
        let samples = [
            sample("one", NOW - 10 * HOUR, 0.5, NOW - HOUR / 2),
            sample("one", NOW - HOUR, 0.88, NOW - HOUR / 2),
            sample("one", NOW - HOUR / 12, 0.01, NOW + 7 * 24 * HOUR),
        ];
        let report = history(&accounts, &samples, Period::Week, 24, NOW - HISTORY, NOW);
        assert!((report.groups[0].burn_per_hour.unwrap() - 4.0).abs() < 0.000_001);
        // The last hour alone saw the 2% of the new window.
        let report = history(&accounts, &samples, Period::Week, 1, NOW - HISTORY, NOW);
        assert!((report.groups[0].burn_per_hour.unwrap() - 2.0).abs() < 0.000_001);
        let member = &report.groups[0].accounts[0];
        assert_eq!((member.remaining, member.resets_at), (Some(98.0), Some(NOW + 7 * 24 * HOUR)));
    }

    #[test]
    fn missing_windows_and_accounts_are_unknown_and_recording_gaps_break_the_curve() {
        let accounts = [account("one", 1.0, 0.3, NOW + 3 * HOUR)];
        let samples = [sample("one", NOW - 2 * HOUR, 0.1, NOW + 3 * HOUR)];
        let report = history(&accounts, &samples, Period::Week, 3, NOW - HISTORY, NOW);
        assert!(report.groups[0].recorded.iter().any(|point| point.remaining.is_none()));
        let session = history(&accounts, &samples, Period::Session, 3, NOW - HISTORY, NOW);
        assert_eq!(session.groups[0].missing_accounts, 1);
        assert!(session.groups[0].remaining.is_none());
        let mut missing = account("two", 2.0, 0.2, NOW + HOUR);
        missing.current = None;
        let report =
            history(&[accounts.into_iter().next().unwrap(), missing], &samples, Period::Week, 3, NOW - HISTORY, NOW);
        assert_eq!(report.groups[0].capacity, 300.0);
        assert!(report.groups[0].remaining.is_none());
        assert!(report.groups[0].recorded.iter().all(|point| point.remaining.is_none()));
    }

    #[test]
    fn ended_windows_keep_the_last_reading_and_skip_windows_outside_the_range() {
        let first = NOW - 2 * 24 * HOUR;
        let second = NOW - 9 * 24 * HOUR;
        let samples = [
            sample("one", second - HOUR, 0.4, second),
            sample("one", first - 3 * HOUR, 0.5, first),
            sample("one", first - HOUR, 0.7, first + 30_000),
            sample("one", NOW - HOUR, 0.1, NOW + 5 * 24 * HOUR),
        ];
        let report = history(&[], &samples, Period::Week, 3, NOW - HISTORY, NOW);
        assert_eq!(report.ended.len(), 1);
        assert_eq!(report.ended[0].account, "one");
        assert_eq!(report.ended[0].resets_at, first + 30_000);
        assert_eq!(report.ended[0].used, 0.7);
        let report = history(&[], &samples, Period::Week, 3, second - HOUR, NOW);
        assert_eq!(report.ended.iter().map(|window| window.resets_at).collect::<Vec<_>>(), [second, first + 30_000]);
    }

    #[test]
    fn ended_windows_keep_the_latest_sample_when_reset_drifts_backwards() {
        let reset = NOW - 2 * 24 * HOUR;
        // Chained drifts exceeding RESET_DRIFT end-to-end stay merged, keeping the newest reading.
        let samples = [
            sample("one", reset - 4 * HOUR, 0.1, reset + 12 * 60_000),
            sample("one", reset - 3 * HOUR, 0.2, reset + 6 * 60_000),
            sample("one", reset - HOUR, 0.85, reset),
            // A window whose newer reading pushed its reset past `now` has not ended yet.
            sample("two", NOW - 2 * HOUR, 0.4, NOW - 60_000),
            sample("two", NOW - HOUR, 0.6, NOW + 60_000),
        ];
        let report = history(&[], &samples, Period::Week, 3, NOW - HISTORY, NOW);
        assert_eq!(report.ended.len(), 1);
        assert_eq!(report.ended[0].account, "one");
        assert_eq!(report.ended[0].used, 0.85);
        assert_eq!(report.ended[0].resets_at, reset);
    }
}
