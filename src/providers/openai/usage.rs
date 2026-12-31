//! ChatGPT usage windows and banked resets, from response headers, WebSocket events, and the usage endpoint.

use axum::http::HeaderMap;
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::providers::header;
use crate::usage::{BankedReset, Usage, Window};

/// `x-codex-primary-*` and `x-codex-secondary-*`: used percent, window minutes, and reset time.
pub fn from_headers(headers: &HeaderMap) -> Option<Usage> {
    let now = Utc::now();
    let windows = ["primary", "secondary"]
        .iter()
        .filter_map(|name| {
            let field = |field: &str| header(headers, &format!("x-codex-{name}-{field}"));
            let used = field("used-percent")?.parse::<f64>().ok()?;
            let minutes = field("window-minutes")?.parse::<u64>().ok()?;
            let resets_at = field("reset-after-seconds")
                .and_then(|seconds| seconds.parse::<i64>().ok())
                .and_then(chrono::Duration::try_seconds)
                .and_then(|duration| now.checked_add_signed(duration))
                .or_else(|| field("reset-at").and_then(|at| at.parse::<i64>().ok()).and_then(timestamp))?;
            window(used, minutes.saturating_mul(60), resets_at)
        })
        .collect::<Vec<_>>();
    (!windows.is_empty()).then(|| reading(windows))
}

/// A `rate_limits` object, as in the `codex.rate_limits` WebSocket event: `primary` and `secondary`, each with
/// `used_percent`, `window_minutes`, and `reset_after_seconds` or `reset_at`.
pub fn from_limits(limits: &Value) -> Option<Usage> {
    let now = Utc::now();
    let windows = ["primary", "secondary"]
        .iter()
        .filter_map(|name| {
            let limit = &limits[name];
            let resets_at = limit["reset_after_seconds"]
                .as_i64()
                .and_then(chrono::Duration::try_seconds)
                .and_then(|duration| now.checked_add_signed(duration))
                .or_else(|| limit["reset_at"].as_i64().and_then(timestamp))?;
            window(limit["used_percent"].as_f64()?, limit["window_minutes"].as_u64()?.saturating_mul(60), resets_at)
        })
        .collect::<Vec<_>>();
    (!windows.is_empty()).then(|| reading(windows))
}

/// The latest reset of a window the headers report as used up.
pub fn spent_until(headers: &HeaderMap, now: DateTime<Utc>) -> Option<std::time::Duration> {
    let windows = from_headers(headers)?.windows;
    let latest = windows.iter().filter(|window| window.used >= 1.0).map(|window| window.resets_at).max()?;
    (latest - now).to_std().ok()
}

/// The `wham/usage` response.
pub fn from_usage(value: &Value) -> Usage {
    let now = Utc::now();
    let limit = &value["rate_limit"];
    let windows = ["primary_window", "secondary_window"]
        .iter()
        .filter_map(|name| {
            let window = &limit[name];
            let resets_at = window["reset_at"].as_i64().and_then(timestamp).or_else(|| {
                window["reset_after_seconds"]
                    .as_i64()
                    .and_then(chrono::Duration::try_seconds)
                    .and_then(|d| now.checked_add_signed(d))
            })?;
            self::window(window["used_percent"].as_f64()?, window["limit_window_seconds"].as_u64()?, resets_at)
        })
        .collect();
    Usage {
        limited: limit["limit_reached"] == true || limit["allowed"] == false,
        redeemable: value["rate_limit_reset_credits"]["applicable_available_count"]
            .as_u64()
            .and_then(|count| usize::try_from(count).ok()),
        ..reading(windows)
    }
}

/// Available resets from `wham/rate-limit-reset-credits`, the first to expire first.
pub fn resets(value: &Value) -> Vec<BankedReset> {
    let mut resets = value["credits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|credit| {
            credit["status"] == "available"
                && credit["is_supported_by_plan"] != false
                && credit["reset_type"].as_str().is_none_or(|kind| kind == "codex_rate_limits")
        })
        .filter_map(|credit| {
            let expires_at = DateTime::parse_from_rfc3339(credit["expires_at"].as_str()?).ok()?;
            // A reset without an ID cannot be named when it is spent.
            let id = credit["id"].as_str().filter(|id| !id.trim().is_empty())?;
            Some(BankedReset::new(id.to_string(), Some(expires_at.to_utc())))
        })
        .collect::<Vec<_>>();
    resets.sort_by_key(|reset| reset.expires_at);
    resets
}

fn window(percent: f64, seconds: u64, resets_at: DateTime<Utc>) -> Option<Window> {
    (percent.is_finite() && percent >= 0.0 && seconds > 0).then(|| Window {
        used: percent / 100.0,
        length: std::time::Duration::from_secs(seconds),
        resets_at,
    })
}

fn reading(windows: Vec<Window>) -> Usage {
    let limited = windows.iter().any(|window| window.used >= 1.0);
    Usage { windows, limited, observed: Some(Utc::now()), ..Usage::default() }
}

fn timestamp(seconds: i64) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(seconds, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_reset_after_seconds_does_not_panic() {
        for bad in [i64::MAX, 1_000_000_000_000_000] {
            let mut headers = HeaderMap::new();
            headers.insert("x-codex-primary-used-percent", "50".parse().unwrap());
            headers.insert("x-codex-primary-window-minutes", "300".parse().unwrap());
            headers.insert("x-codex-primary-reset-after-seconds", bad.to_string().parse().unwrap());
            assert!(from_headers(&headers).is_none());

            let limits = serde_json::json!({
                "primary": { "used_percent": 50.0, "window_minutes": u64::MAX, "reset_after_seconds": bad }
            });
            assert!(from_limits(&limits).is_none());

            let usage = serde_json::json!({
                "rate_limit": {
                    "primary_window": { "used_percent": 50.0, "limit_window_seconds": 18000, "reset_after_seconds": bad }
                }
            });
            assert!(from_usage(&usage).windows.is_empty());
        }
    }
}
