//! Read-only reports over the log database. They need no credentials or network access.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};

use super::Outcome;

/// The start of a window written as `30m`, `24h`, or `7d`, in milliseconds since the epoch. A window is at most 366
/// days.
pub fn since(text: &str) -> Option<i64> {
    let (number, unit) = [('m', 60), ('h', 3600), ('d', 86400)]
        .into_iter()
        .find_map(|(unit, seconds)| text.strip_suffix(unit).map(|number| (number, seconds)))?;
    let seconds =
        number.parse::<i64>().ok()?.checked_mul(unit).filter(|seconds| (1..=366 * 86400).contains(seconds))?;
    Some(chrono::Utc::now().timestamp_millis() - seconds * 1000)
}

#[derive(Default)]
pub struct Filter {
    pub since: i64,
    pub client: Option<String>,
    pub ip: Option<String>,
    pub model: Option<String>,
    pub limit: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    Ip,
    Client,
    Model,
    Agent,
    Account,
}

/// A request with its attempts, in order.
const RECORD: &str = "SELECT json_set(r.detail,'$.attempts',json((SELECT json_group_array(json(detail))
    FROM (SELECT detail FROM attempts WHERE request_id=r.id ORDER BY number)))) FROM requests r";
const REQUEST_SUMMARY_SELECT: &str = "SELECT r.id,r.started_at,r.client,r.client_ip,r.user_agent,
    json_extract(r.detail,'$.caller.tailscale_user'),r.model,r.path,r.transport,r.operation,
    json_extract(r.detail,'$.stream'),r.status,r.outcome,r.duration_ms,r.first_output_ms,
    (SELECT json_array(SUM(input_tokens),SUM(output_tokens),SUM(cache_read_tokens),
        SUM(cache_write_tokens),SUM(estimated_usd))
        FROM attempts WHERE request_id=r.id),
    r.session_id,
    (SELECT json_extract(event.value,'$.data') FROM json_each(r.detail,'$.events') event
        WHERE json_extract(event.value,'$.kind')='affinity' ORDER BY CAST(event.key AS INTEGER) DESC LIMIT 1),
    COALESCE((SELECT json_group_array(json(attempt_json)) FROM (
        SELECT json_object('number',a.number,'provider',json_extract(a.detail,'$.provider'),
            'account',a.account,'model',json_extract(a.detail,'$.model'),
            'outcome',json_extract(a.detail,'$.outcome'),'status',json_extract(a.detail,'$.status'),
            'error',json_extract(a.detail,'$.error'),
            'started_at',json_extract(a.detail,'$.started_at'),
            'first_output_ms',json_extract(a.detail,'$.first_output_ms'),
            'upstream_request_id',json_extract(a.detail,'$.upstream_request_id'),
            'duration_ms',json_extract(a.detail,'$.duration_ms'),
            'cache_write_tokens',a.cache_write_tokens,
            'prefix_reused',json_extract(a.detail,'$.prefix.reused'),
            'prefix_changed',json_extract(a.detail,'$.prefix.changed')) AS attempt_json
        FROM attempts a WHERE a.request_id=r.id ORDER BY a.number)),'[]')
    FROM requests r";
const FILTER: &str = "r.started_at>=?1 AND (?2 IS NULL OR r.client=?2) AND (?3 IS NULL OR r.client_ip=?3)
    AND (?4 IS NULL OR r.model=?4)";

fn decode_request_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<RequestSummary> {
    #[derive(serde::Deserialize)]
    struct Totals(Option<i64>, Option<i64>, Option<i64>, Option<i64>, Option<f64>);
    let totals_json: String = row.get(15)?;
    let Totals(input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, estimated_usd) =
        serde_json::from_str(&totals_json).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(15, rusqlite::types::Type::Text, Box::new(error))
        })?;
    let affinity_json: Option<String> = row.get(17)?;
    let affinity = affinity_json
        .map(|value| {
            serde_json::from_str(&value).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(17, rusqlite::types::Type::Text, Box::new(error))
            })
        })
        .transpose()?;
    let attempts_json: String = row.get(18)?;
    let attempts = serde_json::from_str(&attempts_json)
        .map_err(|error| rusqlite::Error::FromSqlConversionFailure(18, rusqlite::types::Type::Text, Box::new(error)))?;
    let mut request = RequestSummary {
        id: row.get(0)?,
        cursor: String::new(),
        started_at: row.get(1)?,
        client: row.get(2)?,
        client_ip: row.get(3)?,
        device: None,
        user_agent: row.get(4)?,
        tailscale_user: row.get(5)?,
        model: row.get(6)?,
        path: row.get(7)?,
        transport: row.get(8)?,
        operation: row.get(9)?,
        stream: row.get::<_, Option<bool>>(10)?.unwrap_or(false),
        status: row.get(11)?,
        outcome: row.get(12)?,
        duration_ms: row.get(13)?,
        first_output_ms: row.get(14)?,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        estimated_usd,
        session_id: row.get(16)?,
        affinity,
        attempts,
    };
    request.cursor = format!("{}:{}", request.started_at, request.id);
    Ok(request)
}

pub struct Database(Connection);

/// One line the server logged, with its fields, including `message`, as they were recorded.
#[derive(Serialize)]
pub struct LogLine {
    pub id: i64,
    pub at: i64,
    pub level: String,
    pub request_id: Option<String>,
    pub fields: BTreeMap<String, Value>,
}

#[derive(Clone, Default)]
pub struct LogFilter {
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub limit: usize,
    pub level: Option<String>,
    pub search: Option<String>,
}

pub struct LogPage {
    pub lines: Vec<LogLine>,
    pub has_more: bool,
    pub has_older: bool,
}

#[derive(Clone, Debug)]
pub struct RequestCursor {
    pub started_at: i64,
    pub id: String,
}

#[derive(Clone, Debug, Default)]
pub struct RequestFilter {
    pub before: Option<RequestCursor>,
    pub after: Option<RequestCursor>,
    pub search: Option<String>,
    /// Only requests that ended in an error, as the failures in [`Database::stats`] do.
    pub failed: bool,
    pub limit: usize,
}

#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct RequestAttempt {
    pub number: i64,
    pub provider: String,
    pub account: String,
    pub model: String,
    pub outcome: String,
    pub status: Option<i64>,
    pub error: Option<String>,
    pub started_at: Option<i64>,
    pub first_output_ms: Option<i64>,
    pub upstream_request_id: Option<String>,
    pub duration_ms: Option<i64>,
    pub cache_write_tokens: Option<u64>,
    pub prefix_reused: Option<usize>,
    pub prefix_changed: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RequestSummary {
    pub id: String,
    pub cursor: String,
    pub started_at: i64,
    pub client: String,
    pub client_ip: Option<String>,
    pub device: Option<String>,
    pub user_agent: Option<String>,
    pub tailscale_user: Option<String>,
    pub model: Option<String>,
    pub path: String,
    pub transport: String,
    pub operation: Option<String>,
    pub stream: bool,
    pub status: Option<i64>,
    pub outcome: String,
    pub duration_ms: Option<i64>,
    pub first_output_ms: Option<i64>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub session_id: Option<String>,
    pub affinity: Option<Value>,
    pub estimated_usd: Option<f64>,
    pub attempts: Vec<RequestAttempt>,
}

pub struct RequestPage {
    pub requests: Vec<RequestSummary>,
    pub has_older: bool,
    pub has_more: bool,
}

#[derive(Serialize)]
pub struct RequestDetail {
    pub request: RequestSummary,
    pub events: Vec<Value>,
    pub logs: Vec<Value>,
    pub logs_truncated: bool,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .context("open logs; start `proxi up` to create them")?;
        db.busy_timeout(Duration::from_secs(2))?;
        Ok(Self(db))
    }

    /// Returns quota readings at or after `since`, ordered by their observed time.
    pub fn quota_samples(&self, since: i64) -> Result<Vec<crate::quota::Sample>> {
        let mut query = self.0.prepare(
            "SELECT account,provider,at,windows FROM quota_samples WHERE at>=?1 ORDER BY at ASC,account ASC,provider ASC",
        )?;
        let rows = query.query_map([since], |row| {
            let windows: String = row.get(3)?;
            Ok(crate::quota::Sample {
                account: row.get(0)?,
                provider: row.get(1)?,
                at: row.get(2)?,
                windows: serde_json::from_str(&windows).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(error))
                })?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn earliest_quota_sample(&self) -> Result<Option<i64>> {
        Ok(self.0.query_row("SELECT MIN(at) FROM quota_samples", [], |row| row.get(0))?)
    }

    fn records(&self, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Value>> {
        let mut query = self.0.prepare(sql)?;
        let rows = query.query_map(params, |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    /// The columns a request list shows, without reading each record.
    pub fn summaries(&self, filter: &Filter) -> Result<Vec<Value>> {
        self.records(
            &format!(
                "SELECT json_object('started_at',r.started_at,'id',r.id,'client',r.client,'client_ip',r.client_ip,
                    'model',r.model,'outcome',r.outcome,'duration_ms',r.duration_ms)
                 FROM requests r WHERE {FILTER} ORDER BY r.started_at DESC LIMIT ?5"
            ),
            params![filter.since, filter.client, filter.ip, filter.model, filter.limit.max(1)],
        )
    }

    pub fn requests(&self, filter: &Filter) -> Result<Vec<Value>> {
        self.records(
            &format!("{RECORD} WHERE {FILTER} ORDER BY r.started_at DESC LIMIT ?5"),
            params![filter.since, filter.client, filter.ip, filter.model, filter.limit.max(1)],
        )
    }

    /// Reads request summaries without loading captured request or response content.
    pub fn request_page(&self, filter: &RequestFilter) -> Result<RequestPage> {
        let forward = filter.after.is_some();
        let cursor = filter.after.as_ref().or(filter.before.as_ref());
        let cursor_time = cursor.map(|cursor| cursor.started_at);
        let cursor_id = cursor.map(|cursor| cursor.id.as_str());
        let comparison = if forward { ">" } else { "<" };
        let sql = format!(
            "{REQUEST_SUMMARY_SELECT}
             WHERE (?1 IS NULL OR instr(lower(r.id),lower(?1))>0 OR instr(lower(r.client),lower(?1))>0
                OR instr(lower(COALESCE(r.client_ip,'')),lower(?1))>0
                OR instr(lower(COALESCE(r.user_agent,'')),lower(?1))>0
                OR instr(lower(COALESCE(r.model,'')),lower(?1))>0 OR instr(lower(r.path),lower(?1))>0)
                AND (?2 IS NULL OR (r.started_at {comparison} ?2 OR (r.started_at=?2 AND r.id {comparison} ?3)))
                AND (NOT ?5 OR r.outcome IN
                    ('error','upstream_error','transport_error','connect_error','refused','rejected'))
             ORDER BY r.started_at {} ,r.id {}
             LIMIT ?4",
            if forward { "ASC" } else { "DESC" },
            if forward { "ASC" } else { "DESC" },
        );
        let fetch_limit = i64::try_from(filter.limit.saturating_add(1)).unwrap_or(i64::MAX);
        let mut statement = self.0.prepare(&sql)?;
        let rows = statement.query_map(
            params![filter.search, cursor_time, cursor_id, fetch_limit, filter.failed],
            decode_request_summary,
        )?;
        let mut requests = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        let has_extra = requests.len() > filter.limit;
        if has_extra {
            requests.pop();
        }
        if forward {
            requests.reverse();
        }
        Ok(RequestPage { requests, has_older: !forward && has_extra, has_more: forward && has_extra })
    }

    /// Reads a bounded set of summaries by ID, including requests still in progress.
    pub fn request_updates(&self, ids: &[String]) -> Result<Vec<RequestSummary>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = (1..=ids.len()).map(|n| format!("?{n}")).collect::<Vec<_>>().join(",");
        let sql = format!("{REQUEST_SUMMARY_SELECT} WHERE r.id IN ({placeholders})");
        let mut statement = self.0.prepare(&sql)?;
        let values = ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect::<Vec<_>>();
        let rows = statement.query_map(values.as_slice(), decode_request_summary)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Request diagnostics without captured prompts or upstream response bodies.
    pub fn request_detail(&self, id: &str) -> Result<Option<RequestDetail>> {
        let snapshot = self.0.unchecked_transaction()?;
        let Some(request) = self.request_updates(&[id.to_owned()])?.pop() else { return Ok(None) };
        let events: String = self.0.query_row(
            "SELECT COALESCE(json_extract(detail,'$.events'),'[]') FROM requests WHERE id=?1",
            [id],
            |row| row.get(0),
        )?;
        let mut logs = self.request_logs(id, Some(501))?;
        let logs_truncated = logs.len() > 500;
        logs.truncate(500);
        snapshot.commit()?;
        Ok(Some(RequestDetail { request, events: serde_json::from_str(&events)?, logs, logs_truncated }))
    }

    /// Reads a bounded log page. Tail and before pages use descending order to keep the nearest rows.
    pub fn log_lines(&self, filter: &LogFilter) -> Result<LogPage> {
        let forward = filter.after.is_some();
        let sql = if forward {
            "SELECT id,at,level,request_id,fields FROM logs
             WHERE (?1 IS NULL OR id>?1) AND (?2 IS NULL OR id<?2)
               AND (?3 IS NULL OR level=?3)
               AND (?4 IS NULL OR instr(lower(fields),lower(?4))>0 OR instr(lower(COALESCE(request_id,'')),lower(?4))>0)
             ORDER BY id ASC LIMIT ?5"
        } else {
            "SELECT id,at,level,request_id,fields FROM logs
             WHERE (?1 IS NULL OR id>?1) AND (?2 IS NULL OR id<?2)
               AND (?3 IS NULL OR level=?3)
               AND (?4 IS NULL OR instr(lower(fields),lower(?4))>0 OR instr(lower(COALESCE(request_id,'')),lower(?4))>0)
             ORDER BY id DESC LIMIT ?5"
        };
        let mut query = self.0.prepare(sql)?;
        let fetch_limit = i64::try_from(filter.limit.saturating_add(1)).unwrap_or(i64::MAX);
        let rows = query
            .query_map(params![filter.after, filter.before, filter.level, filter.search, fetch_limit], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get::<_, String>(4)?))
            })?;
        let mut lines = rows
            .map(|row| {
                let (id, at, level, request_id, fields) = row?;
                Ok(LogLine { id, at, level, request_id, fields: serde_json::from_str(&fields)? })
            })
            .collect::<Result<Vec<_>>>()?;
        let has_extra = lines.len() > filter.limit;
        if has_extra {
            lines.pop();
        }
        if !forward {
            lines.reverse();
        }
        let has_more = forward && has_extra;
        let has_older = !forward && has_extra;
        Ok(LogPage { lines, has_more, has_older })
    }

    /// One request with its server logs and, for a WebSocket connection, its turns.
    pub fn trace(&self, id: &str) -> Result<Value> {
        let record: String = self
            .0
            .query_row(&format!("{RECORD} WHERE r.id=?1"), [id], |row| row.get(0))
            .optional()?
            .context("request ID not found")?;
        let logs = self.request_logs(id, None)?;
        let children = self.records(&format!("{RECORD} WHERE r.parent_id=?1 ORDER BY r.started_at"), [id])?;
        Ok(json!({"request":serde_json::from_str::<Value>(&record)?,"logs":logs,"children":children}))
    }

    fn request_logs(&self, id: &str, limit: Option<i64>) -> Result<Vec<Value>> {
        let mut logs =
            self.0.prepare("SELECT at,level,target,fields FROM logs WHERE request_id=?1 ORDER BY id LIMIT ?2")?;
        let logs = logs
            .query_map(params![id, limit.unwrap_or(-1)], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .map(|row| {
                let (at, level, target, fields) = row?;
                Ok(json!({"at":at,"level":level,"target":target,"fields":serde_json::from_str::<Value>(&fields)?}))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(logs)
    }

    /// Generation requests by group. Retries on the same account count once. By account, the outcome and timings
    /// belong to the account that served the final attempt. Accounts tried before it count a failure.
    pub fn stats(&self, filter: &Filter, group: GroupBy) -> Result<Value> {
        let (key, by_account, served) = match group {
            GroupBy::Ip => ("r.client_ip", "", "1"),
            GroupBy::Client => ("r.client", "", "1"),
            GroupBy::Model => ("r.model", "", "1"),
            GroupBy::Agent => ("r.user_agent", "", "1"),
            GroupBy::Account => (
                "a.account",
                ",a.account",
                // The index holds the numbers too. The table itself would be read with every attempt's large details.
                "MAX(a.number) IS (SELECT MAX(number) FROM attempts INDEXED BY attempts_totals WHERE request_id=r.id)",
            ),
        };
        // Grouping by time first keeps SQLite on the time index instead of walking every stored request by ID.
        let sql = format!(
            "SELECT {key},r.outcome,r.duration_ms,r.first_output_ms,SUM(a.input_tokens),SUM(a.output_tokens),
                SUM(a.cache_read_tokens),SUM(a.cache_write_tokens),
                SUM(a.estimated_usd),COUNT(a.request_id)-COUNT(a.estimated_usd),
                SUM(CASE WHEN a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN a.input_tokens END),
                SUM(CASE WHEN a.input_tokens IS NOT NULL AND a.cache_read_tokens IS NOT NULL THEN a.cache_read_tokens END),
                {served}
             FROM requests r LEFT JOIN attempts a ON a.request_id=r.id
             WHERE {FILTER} AND r.operation IN ('Generate','WebSocket') GROUP BY r.started_at,r.id{by_account}"
        );
        let mut query = self.0.prepare(&sql)?;
        let mut rows = query.query(params![filter.since, filter.client, filter.ip, filter.model])?;
        let mut groups = HashMap::<Option<String>, Group>::new();
        while let Some(row) = rows.next()? {
            let mut name = row.get::<_, Option<String>>(0)?;
            if group == GroupBy::Agent {
                name = name.as_deref().map(agent);
            }
            let served = row.get::<_, bool>(12)?;
            let outcome = if served {
                serde_json::from_value::<Outcome>(Value::String(row.get(1)?)).ok()
            } else {
                Some(Outcome::Error)
            };
            let entry = groups.entry(name).or_default();
            entry.requests += 1;
            match outcome {
                Some(Outcome::Completed) => entry.completed += 1,
                Some(Outcome::ClientDisconnected) => entry.client_disconnected += 1,
                Some(Outcome::InProgress) => entry.in_progress += 1,
                Some(Outcome::Incomplete | Outcome::Interrupted | Outcome::Superseded | Outcome::Cancelled) => {
                    entry.incomplete += 1;
                }
                _ => entry.failed += 1,
            }
            let (duration, first_output) =
                if served { (row.get::<_, Option<i64>>(2)?, row.get::<_, Option<i64>>(3)?) } else { (None, None) };
            let output = row.get::<_, Option<i64>>(5)?;
            // Speed counts the time spent writing output, after the first of it. Only the attempt that produced
            // output reports output tokens, so a request's time is counted once even when grouped by account.
            if let (Some(duration), Some(first_output), Some(output)) = (duration, first_output, output)
                && output > 0
                && duration > first_output
            {
                entry.writing_ms += duration - first_output;
                entry.written += output;
            }
            entry.durations.extend(duration);
            entry.first_outputs.extend(first_output);
            add(&mut entry.input, row.get(4)?);
            add(&mut entry.output, output);
            add(&mut entry.cached, row.get(6)?);
            add(&mut entry.cache_write, row.get(7)?);
            add(&mut entry.cost, row.get(8)?);
            entry.unpriced += row.get::<_, i64>(9)?;
            add(&mut entry.cache_hit_input, row.get(10)?);
            add(&mut entry.cache_hit_reads, row.get(11)?);
        }
        let mut groups = groups.into_iter().collect::<Vec<_>>();
        groups.sort_by(|(a, x), (b, y)| y.requests.cmp(&x.requests).then_with(|| a.cmp(b)));
        let groups = groups.into_iter().take(filter.limit.max(1) as usize).map(|(name, group)| group.report(name));
        Ok(json!({"groups":groups.collect::<Vec<_>>()}))
    }
}

#[derive(Default)]
struct Group {
    requests: u64,
    completed: u64,
    failed: u64,
    incomplete: u64,
    client_disconnected: u64,
    in_progress: u64,
    input: Option<i64>,
    output: Option<i64>,
    cached: Option<i64>,
    cache_write: Option<i64>,
    cache_hit_input: Option<i64>,
    cache_hit_reads: Option<i64>,
    cost: Option<f64>,
    unpriced: i64,
    written: i64,
    writing_ms: i64,
    durations: Vec<i64>,
    first_outputs: Vec<i64>,
}

impl Group {
    fn report(mut self, name: Option<String>) -> Value {
        self.durations.sort_unstable();
        self.first_outputs.sort_unstable();
        json!({
            "group": name,
            "requests": self.requests,
            "completed": self.completed,
            "failed": self.failed,
            "incomplete": self.incomplete,
            "client_disconnected": self.client_disconnected,
            "in_progress": self.in_progress,
            "input_tokens": self.input,
            "output_tokens": self.output,
            "cache_read_tokens": self.cached,
            "cache_write_tokens": self.cache_write,
            "cache_hit_rate": self.cache_hit_reads.zip(self.cache_hit_input).filter(|(_, input)| *input > 0)
                .map(|(cached, input)| cached as f64 / input as f64),
            "cost_usd": self.cost,
            "unpriced_attempts": self.unpriced,
            // Total output over total writing time, so short replies do not dominate the rate.
            "output_tokens_per_second": (self.writing_ms > 0)
                .then(|| self.written as f64 * 1000.0 / self.writing_ms as f64),
            "p50_duration_ms": percentile_sorted(&self.durations, 50),
            "p95_duration_ms": percentile_sorted(&self.durations, 95),
            "p50_first_output_ms": percentile_sorted(&self.first_outputs, 50),
            "p95_first_output_ms": percentile_sorted(&self.first_outputs, 95),
        })
    }
}

fn add<T: std::ops::Add<Output = T> + Copy>(total: &mut Option<T>, value: Option<T>) {
    if let Some(value) = value {
        *total = Some(total.map_or(value, |total| total + value));
    }
}

/// Nearest-rank percentile on an already-sorted slice.
fn percentile_sorted(values: &[i64], percent: usize) -> Option<i64> {
    let rank = (values.len() * percent).div_ceil(100);
    values.get(rank.max(1) - 1).copied()
}

/// Nearest-rank percentile.
#[cfg(test)]
fn percentile(values: &mut [i64], percent: usize) -> Option<i64> {
    values.sort_unstable();
    percentile_sorted(values, percent)
}

/// The product in a user agent, without its version: `claude-cli/2.0.14 (external, cli)` is `claude-cli`.
fn agent(user_agent: &str) -> String {
    let product = user_agent.split_whitespace().next().unwrap_or_default();
    match product.rsplit_once('/') {
        Some((name, version)) if version.starts_with(|c: char| c.is_ascii_digit()) => name.into(),
        _ => product.into(),
    }
}

/// The service runs with a minimal PATH, so also look where the Tailscale app and package managers install it.
/// Returns `None` when Tailscale is not installed so device lookups skip spawning a missing binary repeatedly.
fn tailscale() -> Option<&'static Path> {
    static PROGRAM: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    PROGRAM
        .get_or_init(|| {
            let known = [
                "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
                "/opt/homebrew/bin/tailscale",
                "/usr/local/bin/tailscale",
            ];
            let on_path = std::env::var_os("PATH")
                .and_then(|path| std::env::split_paths(&path).map(|dir| dir.join("tailscale")).find(|p| p.is_file()));
            on_path.or_else(|| known.iter().map(std::path::PathBuf::from).find(|p| p.is_file()))
        })
        .as_deref()
}

/// Device names for addresses, from Tailscale for tailnet addresses. Unknown addresses are left out.
pub async fn device_names<'a>(ips: impl IntoIterator<Item = &'a str>) -> BTreeMap<String, String> {
    let tailnet = ["100.64.0.0/10", "fd7a:115c:a1e0::/48"].map(|net| net.parse::<ipnet::IpNet>().unwrap());
    let lookups = ips.into_iter().collect::<std::collections::BTreeSet<_>>().into_iter().map(|ip| async move {
        let parsed = ip.parse::<std::net::IpAddr>().ok()?;
        if parsed.is_loopback() {
            return Some((ip.to_string(), "this machine".to_string()));
        }
        if !tailnet.iter().any(|net| net.contains(&parsed)) {
            return None;
        }
        let program = tailscale()?;
        let output = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::process::Command::new(program).args(["whois", "--json", ip]).kill_on_drop(true).output(),
        )
        .await
        .ok()?
        .ok()?;
        let whois: Value = serde_json::from_slice(&output.stdout).ok()?;
        let node = &whois["Node"];
        let name = node["ComputedName"].as_str().or_else(|| node["Hostinfo"]["Hostname"].as_str())?;
        Some((ip.to_string(), name.to_string()))
    });
    futures_util::future::join_all(lookups).await.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_drop_versions_and_percentiles_use_nearest_rank() {
        assert_eq!(agent("claude-cli/2.0.14 (external, cli)"), "claude-cli");
        assert_eq!(agent("codex_cli_rs/0.46.0 (Arch Linux; x86_64)"), "codex_cli_rs");
        assert_eq!(agent("OpenAI/Python 1.2.3"), "OpenAI/Python");
        let mut values = vec![5, 1, 4, 2, 3];
        assert_eq!(percentile(&mut values, 50), Some(3));
        assert_eq!(percentile(&mut values, 95), Some(5));
        assert_eq!(percentile(&mut [], 50), None);
    }
}
