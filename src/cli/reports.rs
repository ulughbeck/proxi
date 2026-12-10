//! Request history and statistics commands. These read the log without loading accounts or configuration.

use std::path::Path;

use anyhow::Result;
use proxi::observability::{Database, Filter, GroupBy, device_names};

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum CliGroupBy {
    Ip,
    Client,
    Model,
    // The client application, from its user agent. A plain comment, so `stats --help` lists the values compactly.
    Agent,
    Account,
}

impl From<CliGroupBy> for GroupBy {
    fn from(value: CliGroupBy) -> Self {
        match value {
            CliGroupBy::Ip => GroupBy::Ip,
            CliGroupBy::Client => GroupBy::Client,
            CliGroupBy::Model => GroupBy::Model,
            CliGroupBy::Agent => GroupBy::Agent,
            CliGroupBy::Account => GroupBy::Account,
        }
    }
}

#[derive(clap::Args)]
pub(super) struct LogFilter {
    /// How far back to look, as in 30m, 1h, or 7d.
    #[arg(long, default_value = "24h", value_parser = parse_since)]
    since: i64,
    /// Only this client key's requests.
    #[arg(long)]
    client: Option<String>,
    /// Only requests from this IP.
    #[arg(long)]
    ip: Option<std::net::IpAddr>,
    /// Only this model's requests.
    #[arg(long)]
    model: Option<String>,
    /// Most rows to show.
    #[arg(long, default_value = "100", value_parser = clap::value_parser!(u32).range(1..=10000))]
    limit: u32,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

impl LogFilter {
    fn filter(&self) -> Filter {
        Filter {
            since: self.since,
            client: self.client.clone(),
            ip: self.ip.map(|ip| ip.to_string()),
            model: self.model.clone(),
            limit: self.limit,
        }
    }
}

fn cell(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "-".into(),
        serde_json::Value::String(text) => text.clone(),
        value => value.to_string(),
    }
}

fn device(ip: &serde_json::Value, names: &std::collections::BTreeMap<String, String>) -> String {
    match ip.as_str().and_then(|ip| names.get(ip)) {
        Some(name) => format!("{} ({name})", cell(ip)),
        None => cell(ip),
    }
}

fn print_table(rows: &[Vec<String>]) {
    let mut widths = Vec::new();
    for row in rows {
        widths.resize(widths.len().max(row.len()), 0);
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    for row in rows {
        let line = row.iter().zip(&widths).map(|(cell, width)| format!("{cell:width$}")).collect::<Vec<_>>();
        println!("{}", line.join("  ").trim_end());
    }
}

fn parse_since(text: &str) -> std::result::Result<i64, &'static str> {
    proxi::observability::since(text).ok_or("use a duration such as 30m, 24h, or 7d, up to 366d")
}

pub(super) async fn requests(path: &Path, id: Option<&str>, filter: &LogFilter) -> Result<()> {
    if let Some(id) = id {
        let trace = Database::open(path)?.trace(id)?;
        println!("{}", serde_json::to_string_pretty(&trace)?);
        return Ok(());
    }
    let db = Database::open(path)?;
    if filter.json {
        println!("{}", serde_json::to_string_pretty(&db.requests(&filter.filter())?)?);
        return Ok(());
    }
    let rows = db.summaries(&filter.filter())?;
    let names = device_names(rows.iter().filter_map(|row| row["client_ip"].as_str())).await;
    let mut table =
        vec![["TIME (UTC)", "REQUEST ID", "CLIENT", "IP", "MODEL", "RESULT", "MS"].map(String::from).to_vec()];
    // The log returns the newest rows first so the limit keeps them. The table ends with the newest, beside the prompt.
    for row in rows.iter().rev() {
        let at = row["started_at"].as_i64().and_then(chrono::DateTime::from_timestamp_millis);
        table.push(vec![
            at.map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default(),
            cell(&row["id"]),
            cell(&row["client"]),
            device(&row["client_ip"], &names),
            cell(&row["model"]),
            cell(&row["outcome"]),
            cell(&row["duration_ms"]),
        ]);
    }
    print_table(&table);
    Ok(())
}

pub(super) async fn stats(path: &Path, filter: &LogFilter, group_by: CliGroupBy) -> Result<()> {
    let domain = GroupBy::from(group_by);
    let mut stats = Database::open(path)?.stats(&filter.filter(), domain)?;
    if domain == GroupBy::Ip
        && let Some(groups) = stats["groups"].as_array_mut()
    {
        let names = device_names(groups.iter().filter_map(|group| group["group"].as_str())).await;
        for group in groups {
            if let Some(name) = group["group"].as_str().and_then(|ip| names.get(ip)) {
                group["device"] = name.as_str().into();
            }
        }
    }
    if filter.json {
        println!("{}", serde_json::to_string_pretty(&stats)?);
        return Ok(());
    }
    // The first column is named for what the rows are grouped by, such as MODEL or ACCOUNT.
    let group = clap::ValueEnum::to_possible_value(&group_by)
        .map_or_else(|| "GROUP".into(), |value| value.get_name().to_uppercase());
    let mut table = vec![
        [
            group.as_str(),
            "REQUESTS",
            "OK",
            "FAILED",
            "INPUT",
            "OUTPUT",
            "CACHE HIT",
            "TTFT P50 MS",
            "TTFT P95 MS",
            "TPS",
            "COST USD",
        ]
        .map(String::from)
        .to_vec(),
    ];
    for row in stats["groups"].as_array().into_iter().flatten() {
        let usd = |value: &serde_json::Value| value.as_f64().map_or_else(|| "-".into(), |n| format!("{n:.4}"));
        table.push(vec![
            match row["device"].as_str() {
                Some(name) => format!("{} ({name})", cell(&row["group"])),
                None => cell(&row["group"]),
            },
            cell(&row["requests"]),
            cell(&row["completed"]),
            cell(&row["failed"]),
            cell(&row["input_tokens"]),
            cell(&row["output_tokens"]),
            row["cache_hit_rate"].as_f64().map_or_else(|| "-".into(), |rate| format!("{:.0}%", rate * 100.0)),
            cell(&row["p50_first_output_ms"]),
            cell(&row["p95_first_output_ms"]),
            row["output_tokens_per_second"].as_f64().map_or_else(|| "-".into(), |rate| format!("{rate:.0}")),
            usd(&row["cost_usd"]),
        ]);
    }
    print_table(&table);
    Ok(())
}
