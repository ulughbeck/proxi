//! Account and proxy checks shared by terminal and non-terminal clients.

use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::stream::FuturesOrdered;
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};

use crate::auth::{Account, Store};
use crate::providers::Kind;
use crate::{Error, Registry, Result};

const TIMEOUT: Duration = Duration::from_secs(30);

/// One completed check. Lines contain display-ready details and never contain credentials.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckResult {
    pub name: String,
    pub label: String,
    pub lines: Vec<String>,
    pub problem: Option<String>,
}

impl CheckResult {
    fn new(name: String, label: String, result: std::result::Result<Vec<String>, String>) -> Self {
        match result {
            Ok(lines) => Self { name, label, lines, problem: None },
            Err(problem) => Self { name, label, lines: Vec::new(), problem: Some(problem) },
        }
    }
}

/// A completed collection of checks, in proxy-then-account order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckReport {
    pub checks: Vec<CheckResult>,
}

impl CheckReport {
    pub fn has_problems(&self) -> bool {
        self.checks.iter().any(|check| check.problem.is_some())
    }
}

/// A concurrent set of checks in stable proxy-then-account order.
pub struct CheckSet<'a> {
    /// Names used to report spinner progress, in result order.
    pub names: Vec<String>,
    checks: Pin<Box<dyn Stream<Item = CheckResult> + Send + 'a>>,
}

impl Stream for CheckSet<'_> {
    type Item = CheckResult;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.checks.as_mut().poll_next(context)
    }
}

/// Build concurrent checks in stable proxy-then-account order. Account names and account files are read on blocking
/// workers. The stream emits each result as soon as it and earlier checks finish. A running server passes its
/// `loaded` accounts, which know the refresh tokens that must not be sent again; a file read fresh does not.
pub async fn check_set<'a>(
    registry: &'a Registry,
    store: &Store,
    loaded: &[std::sync::Arc<Account>],
    listen: SocketAddr,
    api_key: Option<&str>,
) -> Result<CheckSet<'a>> {
    let clients = std::sync::Arc::new(crate::transport::Clients::new()?);
    check_set_with_clients(registry, store, loaded, listen, api_key, clients).await
}

pub(crate) async fn check_set_with_clients<'a>(
    registry: &'a Registry,
    store: &Store,
    loaded: &[std::sync::Arc<Account>],
    listen: SocketAddr,
    api_key: Option<&str>,
    clients: std::sync::Arc<crate::transport::Clients>,
) -> Result<CheckSet<'a>> {
    let store_for_names = store.clone();
    let names = tokio::task::spawn_blocking(move || store_for_names.names())
        .await
        .map_err(|error| Error::Configuration(format!("account name task failed: {error}")))??;
    let mut checks = FuturesOrdered::<BoxFuture<'a, CheckResult>>::new();
    checks.push_back(Box::pin(proxy(listen, api_key.map(str::to_owned), clients.clone())));
    let mut pending = std::iter::once("proxy server".to_owned()).chain(names).collect::<Vec<_>>();
    if pending.len() == 1 {
        pending.push("accounts".into());
        checks.push_back(Box::pin(async {
            CheckResult::new("accounts".into(), String::new(), Err("none saved; run `proxi login` to add one".into()))
        }));
    } else {
        for name in pending.iter().skip(1).cloned() {
            let store = store.clone();
            let loaded = loaded.iter().find(|account| account.id == name).cloned();
            checks.push_back(Box::pin(check(registry, store, clients.clone(), loaded, name)));
        }
    }
    Ok(CheckSet { names: pending, checks: Box::pin(checks) })
}

/// Run every check and collect a serializable report.
pub async fn check_all(
    registry: &Registry,
    store: &Store,
    loaded: &[std::sync::Arc<Account>],
    listen: SocketAddr,
    api_key: Option<&str>,
) -> Result<CheckReport> {
    let checks = check_set(registry, store, loaded, listen, api_key).await?;
    Ok(CheckReport { checks: checks.collect().await })
}

pub(crate) async fn check_all_with_clients(
    registry: &Registry,
    store: &Store,
    loaded: &[std::sync::Arc<Account>],
    listen: SocketAddr,
    api_key: Option<&str>,
    clients: std::sync::Arc<crate::transport::Clients>,
) -> Result<CheckReport> {
    let checks = check_set_with_clients(registry, store, loaded, listen, api_key, clients).await?;
    Ok(CheckReport { checks: checks.collect().await })
}

async fn proxy(
    listen: SocketAddr,
    api_key: Option<String>,
    clients: std::sync::Arc<crate::transport::Clients>,
) -> CheckResult {
    let url = format!("http://{}", local(listen));
    let result = async {
        let client = clients.get(crate::transport::Profile::Standard);
        let health = client
            .get(format!("{url}/healthz"))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(|_| "not running; start it with `proxi up`".to_string())?;
        if !health.status().is_success() {
            return Err(format!("another server answered HTTP {} on /healthz", health.status().as_u16()));
        }
        let mut request = client.get(format!("{url}/v1/models")).timeout(Duration::from_secs(5));
        if let Some(key) = api_key {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.map_err(|_| "running, but its model list did not answer".to_string())?;
        match response.status().as_u16() {
            200 => {
                let body = response.bytes().await.map_err(|_| "running, but its model list was cut off".to_string())?;
                let models = serde_json::from_slice::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|value| value["data"].as_array().map(Vec::len))
                    .unwrap_or(0);
                let mut lines = vec![format!("running, {models} models served")];
                lines.extend(reach(listen));
                Ok(lines)
            }
            401 => Err("running, but it rejects the keys in [keys]; is it using another PROXI_HOME?".into()),
            status => Err(format!("running, but its model list returned HTTP {status}")),
        }
    }
    .await;
    let label =
        if listen.ip().is_unspecified() { "listening on all networks".into() } else { format!("http://{listen}") };
    CheckResult::new("proxy server".into(), label, result)
}

/// Where other programs reach the server: this machine, LAN, Tailscale, and other networks.
fn reach(listen: SocketAddr) -> Vec<String> {
    if listen.ip().is_loopback() {
        return vec!["reachable from this machine only".into()];
    }
    let addresses = if listen.ip().is_unspecified() {
        let interfaces = if_addrs::get_if_addrs().unwrap_or_default();
        let mut addresses = vec![local(listen).ip()];
        addresses.extend(
            interfaces
                .iter()
                // Container and virtual-machine bridges are reachable only from this machine.
                .filter(|interface| {
                    !["docker", "br-", "veth", "virbr", "vmnet", "bridge", "cni", "podman"]
                        .iter()
                        .any(|prefix| interface.name.starts_with(prefix))
                })
                .map(|interface| interface.ip())
                // A server on `[::]` also takes IPv4 connections; one on `0.0.0.0` only those.
                .filter(|ip| !ip.is_loopback() && (ip.is_ipv4() || listen.is_ipv6())),
        );
        addresses
    } else {
        vec![listen.ip()]
    };
    let mut kinds: Vec<(&str, Vec<String>)> = Vec::new();
    for ip in addresses {
        let Some(kind) = network(ip) else { continue };
        let url = format!("http://{}", SocketAddr::new(ip, listen.port()));
        match kinds.iter_mut().find(|(name, _)| *name == kind) {
            Some((_, urls)) => urls.push(url),
            None => kinds.push((kind, vec![url])),
        }
    }
    kinds
        .sort_by_key(|(kind, _)| ["this machine", "LAN", "Tailscale", "other networks"].iter().position(|k| k == kind));
    kinds.into_iter().map(|(kind, urls)| format!("{kind}: {}", urls.join(", "))).collect()
}

fn network(ip: IpAddr) -> Option<&'static str> {
    match ip {
        ip if ip.is_loopback() => Some("this machine"),
        IpAddr::V4(ip) if ip.is_link_local() => None,
        // Tailscale gives each device an address in 100.64.0.0/10.
        IpAddr::V4(ip) if ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64 => Some("Tailscale"),
        IpAddr::V4(ip) if ip.is_private() => Some("LAN"),
        IpAddr::V6(ip) if ip.segments()[0] & 0xffc0 == 0xfe80 => None,
        IpAddr::V6(ip) if ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0] => Some("Tailscale"),
        IpAddr::V6(ip) if ip.segments()[0] & 0xfe00 == 0xfc00 => Some("LAN"),
        _ => Some("other networks"),
    }
}

async fn check(
    registry: &Registry,
    store: Store,
    clients: std::sync::Arc<crate::transport::Clients>,
    loaded: Option<std::sync::Arc<Account>>,
    name: String,
) -> CheckResult {
    let account = match loaded {
        Some(account) => account,
        None => {
            let store_for_read = store.clone();
            let id = name.clone();
            let record = match tokio::task::spawn_blocking(move || store_for_read.read(&id))
                .await
                .map_err(|error| Error::Configuration(format!("account read task failed: {error}")))
                .and_then(|record| record)
            {
                Ok(record) => record,
                Err(error) => {
                    return CheckResult::new(
                        name,
                        String::new(),
                        Err(format!("cannot read the account file: {error}")),
                    );
                }
            };
            let Some(provider) = registry.get(&record.provider) else {
                let result = Err(format!("unknown provider {}", record.provider));
                return CheckResult::new(name, record.provider, result);
            };
            std::sync::Arc::new(Account::new(record, provider.clone(), store))
        }
    };
    let provider = &account.provider;
    let label = format!("{}{}", provider.label(), if provider.kind() == Kind::ApiKey { " [API key]" } else { "" });
    let client = clients.get(provider.http_profile());
    let result = async {
        let credentials = match tokio::time::timeout(TIMEOUT, account.credentials(client, None)).await {
            Ok(credentials) => credentials,
            Err(_) => {
                // The refresh goes on by itself, and this process must not end before its tokens are saved.
                let _ = tokio::time::timeout(TIMEOUT, account.settled()).await;
                return Err("token refresh timed out".to_string());
            }
        };
        let credentials =
            credentials.map_err(|error| format!("cannot load or refresh credentials: {}", describe(&error)))?;
        let mut lines = tokio::time::timeout(TIMEOUT, provider.check(client, &credentials))
            .await
            .map_err(|_| "no answer within 30 seconds".to_string())?
            .map_err(|error| describe(&error))?;
        // Usage is extra detail. An account whose usage cannot be read still works.
        match tokio::time::timeout(TIMEOUT, provider.read_usage(client, &credentials, None)).await {
            Ok(Ok(Some(usage))) => {
                lines.extend([usage.limits(chrono::Utc::now()), usage.banked()].into_iter().flatten())
            }
            Ok(Ok(None)) => {}
            Ok(Err(error)) => lines.push(format!("usage unreadable: {}", describe(&error))),
            Err(_) => lines.push("usage unreadable: no answer within 30 seconds".into()),
        }
        if let Some(expiry) = credentials.expires_at.filter(|_| provider.kind() == Kind::Subscription) {
            let local = expiry.with_timezone(&chrono::Local);
            lines.push(format!("token renews after {}", local.format("%Y-%m-%d %H:%M")));
        }
        Ok(lines)
    }
    .await;
    CheckResult::new(name, label, result)
}

fn describe(error: &Error) -> String {
    match error {
        Error::Transport(source) => {
            let mut text = String::from("connection failed");
            let mut cause: Option<&dyn std::error::Error> = Some(source);
            while let Some(error) = cause {
                text.push_str(": ");
                text.push_str(&error.to_string());
                cause = error.source();
            }
            text
        }
        Error::Upstream { status, message, .. } | Error::Relayed { status, message, .. } => {
            format!("{message} (HTTP {status})")
        }
        Error::PlanLimit { message, .. } => format!("{message} (HTTP 429)"),
        error => error.to_string(),
    }
}

/// Where this machine reaches a server: a server on every interface also answers on loopback.
pub fn local(mut address: SocketAddr) -> SocketAddr {
    if address.ip().is_unspecified() {
        address.set_ip(match address {
            SocketAddr::V4(_) => std::net::Ipv4Addr::LOCALHOST.into(),
            SocketAddr::V6(_) => std::net::Ipv6Addr::LOCALHOST.into(),
        });
    }
    address
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_sorted_into_networks() {
        let kind = |ip: &str| network(ip.parse().unwrap());
        assert_eq!(kind("127.0.0.1"), Some("this machine"));
        assert_eq!(kind("192.168.1.23"), Some("LAN"));
        assert_eq!(kind("10.0.0.5"), Some("LAN"));
        assert_eq!(kind("100.101.102.103"), Some("Tailscale"));
        assert_eq!(kind("fd7a:115c:a1e0::1"), Some("Tailscale"));
        assert_eq!(kind("100.128.0.1"), Some("other networks"));
        assert_eq!(kind("203.0.113.7"), Some("other networks"));
        assert_eq!(kind("169.254.1.1"), None);
        assert_eq!(kind("fe80::1"), None);
    }

    #[test]
    fn a_loopback_server_is_reachable_only_here() {
        assert_eq!(reach("127.0.0.1:7769".parse().unwrap()), ["reachable from this machine only"]);
        assert_eq!(reach("100.101.102.103:7769".parse().unwrap()), ["Tailscale: http://100.101.102.103:7769"]);
    }
}
