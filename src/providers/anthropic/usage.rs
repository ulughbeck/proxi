//! Claude subscription usage, from rate-limit headers and the usage endpoint, and the account's banked resets.

use axum::http::HeaderMap;
use serde_json::Value;

use crate::providers::{header, reset_time};

const FIVE_HOURS: std::time::Duration = std::time::Duration::from_secs(5 * 3600);
const WEEK: std::time::Duration = std::time::Duration::from_secs(7 * 86_400);

/// `anthropic-ratelimit-unified-5h-*` and `-7d-*`: utilization from 0 to 1, a reset time, and a status.
pub fn from_headers(headers: &HeaderMap) -> Option<crate::usage::Usage> {
    let windows = [("5h", FIVE_HOURS), ("7d", WEEK)]
        .iter()
        .filter_map(|(name, length)| {
            let field = |field: &str| header(headers, &format!("anthropic-ratelimit-unified-{name}-{field}"));
            let used = field("utilization")?.parse::<f64>().ok().filter(|used| used.is_finite() && *used >= 0.0)?;
            let resets_at = reset_time(&field("reset")?)?;
            Some(crate::usage::Window { used, length: *length, resets_at })
        })
        .collect::<Vec<_>>();
    if windows.is_empty() {
        return None;
    }
    let limited = ["5h", "7d"].iter().any(|name| {
        header(headers, &format!("anthropic-ratelimit-unified-{name}-status"))
            .is_some_and(|status| status.eq_ignore_ascii_case("rejected"))
    });
    Some(crate::usage::Usage { windows, limited, observed: Some(chrono::Utc::now()), ..Default::default() })
}

/// `five_hour` and `seven_day`, each with `utilization` from 0 to 100 and `resets_at`. Newer responses list
/// `limits` instead, by `kind`. Limits for one model, such as `seven_day_opus` or `weekly_scoped`, are left out,
/// since other models stay available.
pub fn from_endpoint(value: &Value) -> Option<crate::usage::Usage> {
    let window = |percent: &Value, resets_at: &Value, length| {
        let percent = percent.as_f64().filter(|percent| percent.is_finite() && *percent >= 0.0)?;
        let resets_at = resets_at
            .as_str()
            .and_then(reset_time)
            .or_else(|| resets_at.as_i64().and_then(|at| chrono::DateTime::from_timestamp(at, 0)))?;
        Some(crate::usage::Window { used: percent / 100.0, length, resets_at })
    };
    let mut windows = [("five_hour", FIVE_HOURS), ("seven_day", WEEK)]
        .iter()
        .filter_map(|(name, length)| window(&value[name]["utilization"], &value[name]["resets_at"], *length))
        .collect::<Vec<_>>();
    if windows.is_empty() {
        windows = value["limits"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|limit| {
                let length = match limit["kind"].as_str()? {
                    "session" => FIVE_HOURS,
                    "weekly_all" => WEEK,
                    _ => return None,
                };
                window(&limit["percent"], &limit["resets_at"], length)
            })
            .collect();
    }
    (!windows.is_empty()).then(|| crate::usage::Usage {
        windows,
        observed: Some(chrono::Utc::now()),
        ..Default::default()
    })
}

/// Banked resets from the usage endpoint's `cedar_ember` block, the ones that can be spent now first, and how
/// many can be. Each grant holds one or more resets. A block it cannot read gives none.
pub fn reset_grants(
    block: &Value,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<(Vec<crate::usage::BankedReset>, usize)> {
    let time = |value: &Value| match value {
        Value::Null => Some(None),
        value => value.as_str().and_then(reset_time).map(Some),
    };
    let eligible = block["eligible"].as_bool()?;
    let at_limit = block["at_limit"].as_bool().unwrap_or(false);
    let cooling = time(&block["cooldown_until"])?.is_some_and(|until| until > now);
    let next = block["next_grant_id"].as_str();
    let mut grants = Vec::new();
    for grant in block["grants"].as_array().map_or(&[][..], Vec::as_slice) {
        let id = grant["id"].as_str()?;
        let left = grant["resets_left"].as_u64()?.min(100);
        let (starts, ends) = (time(&grant["starts_at"])?, time(&grant["ends_at"])?);
        if grant["paused"] == true || left == 0 || ends.is_some_and(|ends| ends <= now) {
            continue;
        }
        // A grant that does not say it can be spent now is not spent.
        let usable = eligible
            && !cooling
            && grant["usable_now"] == true
            && starts.is_none_or(|starts| starts <= now)
            && (at_limit || grant["use_requires_limit"] == false);
        grants.push((usable, next == Some(id), id, ends, left));
    }
    let expiry =
        |ends: &Option<chrono::DateTime<chrono::Utc>>| ends.unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC);
    grants.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(expiry(&a.3).cmp(&expiry(&b.3))).then(a.2.cmp(b.2)));
    let usable = grants.iter().filter(|grant| grant.0).map(|grant| grant.4 as usize).sum();
    let resets = grants
        .iter()
        .flat_map(|(_, _, id, ends, left)| {
            std::iter::repeat_n(crate::usage::BankedReset { id: id.to_string(), expires_at: *ends }, *left as usize)
        })
        .collect();
    Some((resets, usable))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn usage_is_read_as_percentages_from_either_shape() {
        let reading = from_endpoint(&json!({
            "five_hour":{"utilization":0.5,"resets_at":"2030-01-01T05:00:00Z"},
            "seven_day":{"utilization":42.5,"resets_at":"2030-01-07T00:00:00+00:00"},
            "seven_day_sonnet":{"utilization":99.0,"resets_at":"2030-01-07T00:00:00Z"}
        }))
        .unwrap();
        let used = reading.windows.iter().map(|window| window.used).collect::<Vec<_>>();
        assert_eq!(used, [0.005, 0.425]);
        let reading = from_endpoint(&json!({"five_hour":null,"seven_day":null,"limits":[
            {"kind":"session","percent":10,"resets_at":"2030-01-01T05:00:00Z"},
            {"kind":"weekly_all","percent":64,"resets_at":"2030-01-07T00:00:00Z"},
            {"kind":"weekly_scoped","percent":100,"resets_at":"2030-01-07T00:00:00Z","scope":{"model":{"display_name":"Fable"}}}
        ]}))
        .unwrap();
        let windows = reading.windows.iter().map(|window| (window.used, window.length)).collect::<Vec<_>>();
        assert_eq!(windows, [(0.1, FIVE_HOURS), (0.64, WEEK)]);
        assert!(from_endpoint(&json!({"extra_usage":{"is_enabled":false}})).is_none());
    }

    #[test]
    fn reset_grants_count_only_what_can_be_spent_now() {
        let now = chrono::Utc::now();
        let grant = |id: &str, extra: Value| {
            let mut grant = json!({"id":id,"resets_total":2,"resets_left":2,"usable_now":true});
            grant.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            grant
        };
        let block = json!({"eligible":true,"at_limit":false,"next_grant_id":"b","grants":[
            grant("a", json!({})),
            grant("b", json!({"use_requires_limit":false,"ends_at":"2030-01-01T00:00:00Z"})),
            grant("c", json!({"paused":true})),
            grant("d", json!({"ends_at":"2000-01-01T00:00:00Z"})),
        ]});
        let (resets, usable) = reset_grants(&block, now).unwrap();
        // `a` needs the account at its limit; `c` is paused and `d` has ended.
        assert_eq!(resets.iter().map(|reset| reset.id.as_str()).collect::<Vec<_>>(), ["b", "b", "a", "a"]);
        assert_eq!(usable, 2);
        let mut cooling = block.clone();
        cooling["cooldown_until"] = json!((now + chrono::Duration::hours(1)).to_rfc3339());
        assert_eq!(reset_grants(&cooling, now).unwrap().1, 0);
        assert_eq!(reset_grants(&json!({"eligible":false,"ineligible_reason":"tier"}), now).unwrap(), (vec![], 0));
        // An unreadable block gives no resets rather than a guess.
        assert!(reset_grants(&json!({"grants":[]}), now).is_none());
        assert!(reset_grants(&json!({"eligible":true,"grants":[{"id":"x","resets_left":"1"}]}), now).is_none());
    }
}
