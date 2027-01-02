//! Server startup and shutdown shared by CLI and embedded hosts. The host owns signals and logging setup.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::auth::Store;
use crate::{Gateway, Registry, Settings};

/// Owns background work. Shutdown gives active jobs ten seconds to finish, including credential writes after rotation.
/// Dropping the owner aborts its async tasks; hosts should call `shutdown` before releasing their runtime.
#[must_use = "keep the background owner alive until shutdown"]
pub struct Background {
    stop: watch::Sender<bool>,
    tasks: JoinSet<()>,
}

impl Background {
    pub(crate) fn new() -> Self {
        Self { stop: watch::channel(false).0, tasks: JoinSet::new() }
    }

    pub(crate) fn stopped(&self) -> watch::Receiver<bool> {
        self.stop.subscribe()
    }

    pub(crate) fn spawn(&mut self, task: impl Future<Output = ()> + Send + 'static) {
        self.tasks.spawn(task);
    }

    fn prices(&mut self, logs: crate::observability::LogStore) {
        let mut stopped = self.stopped();
        self.spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(3600));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    _ = stopped.changed() => return,
                    _ = interval.tick() => {}
                }
                tokio::select! {
                    biased;
                    _ = stopped.changed() => return,
                    result = logs.refresh_prices() => {
                        if let Err(error) = result {
                            tracing::warn!("could not refresh model prices: {error}");
                        }
                    }
                }
            }
        });
    }

    pub async fn shutdown(mut self) {
        self.stop.send_replace(true);
        let drain = async {
            while let Some(result) = self.tasks.join_next().await {
                if let Err(error) = result {
                    tracing::warn!("background task stopped unexpectedly: {error}");
                }
            }
        };
        // `proxi down` waits fifteen seconds. A stalled upstream must leave time for process cleanup.
        if tokio::time::timeout(Duration::from_secs(10), drain).await.is_err() {
            tracing::warn!("background jobs did not finish within ten seconds; stopping them");
            self.tasks.abort_all();
            let _ = tokio::time::timeout(Duration::from_secs(1), self.tasks.shutdown()).await;
        }
    }
}

/// A prepared listener and its gateway. Each host supplies its own shutdown signal.
pub struct Server {
    listener: tokio::net::TcpListener,
    gateway: Arc<Gateway>,
    background: Background,
}

impl Server {
    pub async fn start(registry: Registry, store: Store, settings: Settings, listen: SocketAddr) -> Result<Self> {
        if !listen.ip().is_loopback() && settings.config.keys.is_empty() {
            let path = settings.config_path.as_deref().unwrap_or_else(|| std::path::Path::new("config.toml"));
            bail!("add a key to [keys] in {} before listening outside loopback", path.display());
        }
        let logs = settings.logs.clone();
        let gateway = tokio::task::spawn_blocking(move || Gateway::load(registry, store, settings)).await??;
        if gateway.account_count() == 0 {
            tracing::warn!("no accounts yet; sign in with `proxi login` and they are used without a restart");
        }
        let listener = tokio::net::TcpListener::bind(listen).await.context("binding proxy listener")?;
        gateway.admin.listening(listener.local_addr()?);
        let mut background = gateway.start_upkeep();
        if let Some(logs) = logs {
            background.prices(logs);
        }
        Ok(Self { listener, gateway, background })
    }

    pub fn address(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub fn gateway(&self) -> &Arc<Gateway> {
        &self.gateway
    }

    /// Stops accepting connections, drains requests, then waits for background jobs to finish.
    pub async fn serve(self, shutdown: impl Future<Output = ()> + Send + 'static) -> std::io::Result<()> {
        let Self { listener, gateway, background } = self;
        let result = axum::serve(listener, gateway.router().into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(shutdown)
            .await;
        // A refresh whose client left runs by itself. It ends within the fifteen seconds `proxi down` waits, or is lost.
        let settled =
            futures_util::future::join_all(gateway.accounts().into_iter().map(|a| async move { a.settled().await }));
        let (_, settled) = tokio::join!(background.shutdown(), tokio::time::timeout(Duration::from_secs(12), settled));
        if settled.is_err() {
            tracing::warn!("a token refresh did not finish within twelve seconds; its account may need a new sign-in");
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_stalled_background_job_cannot_block_shutdown() {
        let mut background = Background::new();
        let held = Arc::new(());
        let weak = Arc::downgrade(&held);
        background.spawn(async move {
            let _held = held;
            std::future::pending::<()>().await;
        });
        let start = tokio::time::Instant::now();
        background.shutdown().await;
        assert!(tokio::time::Instant::now() - start <= Duration::from_secs(11));
        assert!(weak.upgrade().is_none());
    }
}
