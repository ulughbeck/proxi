//! Terminal commands and presentation. Compiled only into the CLI binary.

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use proxi::accounts::Accounts;
use proxi::auth::{Secret, Store};
use proxi::observability::LogStore;
use proxi::{Registry, Settings};
use tracing_subscriber::prelude::*;

use reports::{CliGroupBy, LogFilter};

mod doctor;
mod interactive;
mod reports;
mod server_log;
mod service;
mod sign_in;
mod web;

#[derive(Parser)]
#[command(version, about = "A local proxy for all your AI providers", disable_help_subcommand = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start the proxy.
    Up {
        /// Listen address for this run, instead of `server.listen`.
        #[arg(long)]
        listen: Option<SocketAddr>,
        /// Run in the background until stopped.
        #[arg(short, long, conflicts_with = "keep_alive")]
        detach: bool,
        /// Install as a launchd or systemd service that starts at login and restarts on exit.
        #[arg(long)]
        keep_alive: bool,
    },
    /// Stop the proxy and remove its service.
    Down,
    /// Open the proxy's web page in your browser.
    Web,
    /// Show the proxy's log.
    Logs {
        /// How many recent lines to show.
        #[arg(long, default_value = "50")]
        lines: usize,
        /// Exit instead of following new lines.
        #[arg(long)]
        no_follow: bool,
    },
    /// Sign in to a provider.
    Login {
        /// Provider ID. Without one, shows a menu.
        provider: Option<String>,
        /// Account name. A saved one signs in to that account again.
        #[arg(long)]
        name: Option<String>,
        /// Paste the redirect URL, for a browser on another machine.
        #[arg(long)]
        manual: bool,
        /// Sign in to ChatGPT with a device code.
        #[arg(long, conflicts_with = "manual")]
        device: bool,
        /// Import a credential file, or pick from the logins found here.
        #[arg(long, value_name = "FILE", num_args = 0..=1, conflicts_with_all = ["manual", "device"])]
        import: Option<Option<PathBuf>>,
    },
    /// Sign out of a provider.
    Logout {
        /// Account name. Without one, shows a menu.
        name: Option<String>,
    },
    /// Check the proxy and every account.
    Doctor {
        /// Address of the proxy, instead of `server.listen`.
        #[arg(long)]
        listen: Option<SocketAddr>,
    },
    /// List recent requests.
    Requests {
        /// Show this request in full, as JSON.
        id: Option<String>,
        #[command(flatten)]
        filter: LogFilter,
    },
    /// Show usage statistics.
    Stats {
        #[command(flatten)]
        filter: LogFilter,
        /// What to group requests by.
        #[arg(long, value_enum, default_value = "ip")]
        group_by: CliGroupBy,
    },
}

/// `<home>/<name>`, where home is `PROXI_HOME` or `~/.proxi`. Everything proxi keeps lives in one home, so the
/// settings, accounts, model cache, and request log always describe the same accounts.
fn path(name: &str) -> PathBuf {
    home().join(name)
}

fn home() -> PathBuf {
    let set = |variable: &str| std::env::var_os(variable).filter(|path| !path.is_empty()).map(PathBuf::from);
    set("PROXI_HOME")
        .or_else(|| set("HOME").or_else(|| set("USERPROFILE")).map(|home| home.join(".proxi")))
        .unwrap_or_else(|| PathBuf::from(".proxi"))
}

pub(super) async fn run() -> Result<()> {
    let cli = Cli::parse();
    // Reports and the server log only read files. They need no credentials or configuration writes.
    match &cli.command {
        Command::Logs { lines, no_follow } => {
            return server_log::show(&std::path::absolute(home())?, *lines, !no_follow);
        }
        Command::Down => return service::down(&std::path::absolute(home())?),
        Command::Web => return web::open(&home()).await,
        Command::Requests { id, filter } => {
            return reports::requests(&path("logs.sqlite"), id.as_deref(), filter).await;
        }
        Command::Stats { filter, group_by } => return reports::stats(&path("logs.sqlite"), filter, *group_by).await,
        _ => {}
    }
    // `login` and `doctor` talk to the upstreams too, so they present as the same client versions as `up`.
    let config_path = path("config.toml");
    // The first run writes the defaults, so there is a file to edit. A home that cannot be written still works.
    match proxi::config::Config::create_default(&config_path) {
        Ok(true) => eprintln!("Created {} with the default settings.", config_path.display()),
        Ok(false) => {}
        Err(error) => eprintln!("Could not create {}: {error}", config_path.display()),
    }
    let store = Store::new(path("auth"));
    let accounts = Accounts::new(store.clone(), config_path.clone());
    interactive::report_config(&accounts, &accounts.sync());
    let config = match proxi::config::Config::load(&config_path) {
        Ok(config) => config,
        Err(error) => {
            let error = anyhow::Error::from(error);
            // A server without a terminal records why it cannot start where `proxi logs` finds it.
            if matches!(cli.command, Command::Up { detach: false, keep_alive: false, .. })
                && let Ok(logs) = LogStore::open_without_prune(&path("logs.sqlite"))
            {
                tracing_subscriber::registry().with(logs.layer()).init();
                tracing::error!("proxi stopped: {error:#}");
                let _ = logs.flush().await;
            }
            return Err(error);
        }
    };
    let registry = Registry::builtins();
    match cli.command {
        Command::Up { listen, detach, keep_alive } => {
            let address = listen.unwrap_or(config.server.listen);
            if detach || keep_alive {
                let launch = service::Launch { home: std::path::absolute(home())?, address, listen };
                return if detach { service::detach(&launch) } else { service::keep_alive(&launch) };
            }
            let logs = LogStore::open(&path("logs.sqlite"), &config.observability)?;
            let ansi = std::io::IsTerminal::is_terminal(&std::io::stderr());
            tracing_subscriber::registry()
                .with(config.server.filter()?)
                .with(tracing_subscriber::fmt::layer().with_target(false).with_ansi(ansi).with_writer(std::io::stderr))
                .with(logs.layer())
                .init();
            // A server without a terminal has only the request log, so why it stopped or crashed goes there too.
            let panic = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                tracing::error!("proxi crashed: {info}");
                panic(info);
            }));
            let served = serve(config, &config_path, registry, store.clone(), address, &logs).await;
            if let Err(error) = &served {
                tracing::error!("proxi stopped: {error:#}");
            }
            logs.flush().await?;
            served?;
        }
        Command::Login { provider, name, import: Some(file), .. } => {
            interactive::import(&registry, &accounts, file, provider.as_deref(), name)?;
        }
        Command::Login { provider, name, manual, device, import: None } => {
            let options = interactive::Options { name, manual, device };
            interactive::login(&registry, &accounts, provider.as_deref(), options).await?;
        }
        Command::Logout { name } => interactive::logout(&registry, &accounts, name)?,
        Command::Doctor { listen } => {
            let key = config.keys.values().next().map(Secret::expose);
            // The running server's own address first, since `up --listen` may have moved it for that run.
            let listen = listen.or_else(|| service::address(&home())).unwrap_or(config.server.listen);
            if !doctor::run(&registry, &store, listen, key).await? {
                std::process::exit(1);
            }
        }
        Command::Requests { .. } | Command::Stats { .. } | Command::Logs { .. } | Command::Down | Command::Web => {
            unreachable!("handled before configuration")
        }
    }
    Ok(())
}

/// Serves until interrupted. An error ends the server, and its caller records it in the request log.
async fn serve(
    config: proxi::config::Config,
    config_path: &std::path::Path,
    registry: Registry,
    store: Store,
    listen: SocketAddr,
    logs: &LogStore,
) -> Result<()> {
    let server = proxi::runtime::Server::start(
        registry,
        store,
        Settings {
            config,
            config_path: Some(config_path.to_path_buf()),
            models: Some(path("models.json")),
            compactions: Some(path("compactions.json")),
            resets: Some(path("resets.json")),
            logs: Some(logs.clone()),
        },
        listen,
    )
    .await?;
    let address = server.address()?;
    let _pid = service::PidFile::create(&home(), address);
    tracing::info!("listening on http://{address} with {} account(s)", server.gateway().account_count());
    server.serve(shutdown()).await?;
    Ok(())
}

async fn shutdown() {
    #[cfg(unix)]
    {
        let terminate = async {
            if let Ok(mut signal) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                signal.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate => {} }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
