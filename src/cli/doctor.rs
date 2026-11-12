//! `proxi doctor`: renders checks that generate nothing.

use std::io::{IsTerminal, Write};
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Result;
use futures_util::StreamExt;
use proxi::Registry;
use proxi::auth::Store;
use proxi::diagnostics::{CheckResult, check_set};

/// Prints the proxy and account checks as they finish in order. Returns whether everything works.
pub async fn run(registry: &Registry, store: &Store, listen: SocketAddr, api_key: Option<&str>) -> Result<bool> {
    let mut checks = check_set(registry, store, &[], listen, api_key).await?;
    let color = std::io::stdout().is_terminal();
    let spinner = color && std::io::stderr().is_terminal();
    let mut ticks = tokio::time::interval(Duration::from_millis(80));
    let mut rows = Vec::new();
    let mut frames = SPINNER.iter().cycle();
    while let Some(next) = checks.names.get(rows.len()).cloned() {
        tokio::select! {
            row = checks.next() => {
                let row = row.expect("one check per pending name");
                if spinner {
                    eprint!("\r\x1b[2K");
                }
                print(&row, color);
                rows.push(row);
            }
            _ = ticks.tick(), if spinner => {
                let frame = frames.next().expect("endless");
                eprint!("\r\x1b[2K{frame} checking {next}");
                std::io::stderr().flush()?;
            }
        }
    }
    let problems = rows.iter().filter(|row| row.problem.is_some()).count();
    let paint = |code: &str, text: &str| paint(color, code, text);
    match problems {
        0 => println!("{} Everything works.", paint("32", "•")),
        1 => println!("{} 1 problem found.", paint("31", "!")),
        count => println!("{} {count} problems found.", paint("31", "!")),
    }
    Ok(problems == 0)
}

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn paint(color: bool, code: &str, text: &str) -> String {
    if color { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_string() }
}

fn print(row: &CheckResult, color: bool) {
    let paint = |code: &str, text: &str| paint(color, code, text);
    let mark = if row.problem.is_some() { paint("31", "✗") } else { paint("32", "✓") };
    let label = if row.label.is_empty() { String::new() } else { paint("2", &format!(" · {}", row.label)) };
    println!("[{mark}] {}{label}", paint("1", &row.name));
    for line in &row.lines {
        println!("    • {line}");
    }
    if let Some(problem) = &row.problem {
        println!("    {} {problem}", paint("31", "✗"));
    }
    println!();
}
