//! Opens the page on the running gateway, without changing its settings or accounts.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::process::Command;

use super::service;

pub(super) async fn open(home: &Path) -> Result<()> {
    let address = match service::address(home) {
        Some(address) => address,
        None => proxi::config::Config::load(&home.join("config.toml"))?.server.listen,
    };
    let url = format!("http://{}/", proxi::diagnostics::local(address));
    let running = proxi::gateway::http_client()?
        .get(format!("{url}healthz"))
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .is_ok_and(|response| response.status().is_success());
    if !running {
        bail!("proxi is not running at {url}; start it with `proxi up`");
    }
    let mut command = match std::env::consts::OS {
        "macos" => Command::new("open"),
        "linux" => Command::new("xdg-open"),
        "windows" => {
            let mut command = Command::new("rundll32");
            command.arg("url.dll,FileProtocolHandler");
            command
        }
        _ => bail!("open {url} in your browser"),
    };
    let status = command
        .arg(&url)
        .stdin(Stdio::null())
        .status()
        .await
        .with_context(|| format!("could not open the browser; open {url}"))?;
    if !status.success() {
        bail!("could not open the browser; open {url}");
    }
    println!("Opened {url}");
    Ok(())
}
