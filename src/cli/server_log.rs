//! `proxi logs`, which shows what the server logged from the request log, where every server logs, with or
//! without a terminal.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use chrono::DateTime;
use proxi::observability::{Database, LogFilter, LogLine};
use serde_json::Value;

/// `proxi logs`: prints the last `lines` lines the server logged, then with `follow`, the ones it logs next until
/// interrupted.
pub fn show(home: &Path, lines: usize, follow: bool) -> Result<()> {
    let db = Database::open(&home.join("logs.sqlite"))?;
    let shown = db.log_lines(&LogFilter { limit: lines, ..Default::default() })?.lines;
    let mut stdout = std::io::stdout();
    for line in &shown {
        writeln!(stdout, "{}", format(line))?;
    }
    stdout.flush()?;
    if !follow {
        return Ok(());
    }
    let mut after = match shown.last() {
        Some(line) => line.id,
        None => db.log_lines(&LogFilter { limit: 1, ..Default::default() })?.lines.last().map_or(0, |line| line.id),
    };
    loop {
        std::thread::sleep(Duration::from_millis(500));
        for line in db.log_lines(&LogFilter { after: Some(after), limit: 1000, ..Default::default() })?.lines {
            writeln!(stdout, "{}", format(&line))?;
            after = line.id;
        }
        stdout.flush()?;
    }
}

/// A line as the server prints it to a terminal: time, level, the request it belongs to, message, and fields.
fn format(line: &LogLine) -> String {
    let at = DateTime::from_timestamp_millis(line.at)
        .map(|at| at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_default();
    let mut text = format!("{at} {:>5} ", line.level);
    if let Some(id) = &line.request_id {
        text.push_str(&format!("request{{request_id={id}}}: "));
    }
    if let Some(Value::String(message)) = line.fields.get("message") {
        text.push_str(message);
    }
    for (name, value) in line.fields.iter().filter(|(name, _)| *name != "message") {
        let value = match value {
            Value::String(value) => value.clone(),
            value => value.to_string(),
        };
        text.push_str(&format!(" {name}={value}"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_line_reads_as_the_terminal_shows_it() {
        let line = LogLine {
            id: 1,
            at: 1_793_122_673_603,
            level: "INFO".into(),
            request_id: Some("e93fadef".into()),
            fields: [
                ("message".into(), Value::from("account accepted request")),
                ("account".into(), Value::from("anthropic-azamat")),
                ("model".into(), Value::from("\"claude-opus-5-5\"")),
                ("seconds".into(), Value::from(60)),
            ]
            .into(),
        };
        assert_eq!(
            format(&line),
            "2026-10-27T17:37:53.603Z  INFO request{request_id=e93fadef}: account accepted request \
             account=anthropic-azamat model=\"claude-opus-5-5\" seconds=60"
        );
    }
}
