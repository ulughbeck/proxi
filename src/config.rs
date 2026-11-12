//! `~/.proxi/config.toml`, where every setting lives. The first command writes it with the defaults, and each saved
//! account gets a section in it. A setting removed from the file takes its default.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Deserializer};

use crate::{Error, Result};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Config {
    #[serde(deserialize_with = "dashboard_password")]
    pub dashboard_password: Option<crate::auth::Secret>,
    pub server: Server,
    pub routing: Routing,
    pub banked_resets: BankedResets,
    pub clients: Clients,
    pub observability: Observability,
    /// Settings for one saved account, by account name.
    pub accounts: HashMap<String, AccountConfig>,
}

fn dashboard_password<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<crate::auth::Secret>, D::Error> {
    Option::<crate::auth::Secret>::deserialize(deserializer)
        .map(|password| password.filter(|password| !password.expose().is_empty()))
}

impl Config {
    /// Parses and validates settings text. Management writes use this before replacing the file.
    pub(crate) fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text).map_err(|error: toml::de::Error| {
            let position = error.span().and_then(|span| text.get(..span.start)).map(|before| {
                let line = before.bytes().filter(|byte| *byte == b'\n').count() + 1;
                let column = before.rsplit('\n').next().unwrap_or_default().chars().count() + 1;
                format!(" at line {line}, column {column}")
            });
            Error::Configuration(format!("invalid TOML{}", position.unwrap_or_default()))
        })?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        let routing = &self.routing;
        self.server.filter()?;
        if self.observability.retention_days == 0 || self.observability.max_requests == 0 {
            return Err(Error::Configuration("observability retention-days and max-requests must be positive".into()));
        }
        if !(0.0..=1.0).contains(&routing.avoid_above) {
            return Err(Error::Configuration("routing.avoid-above must be between 0 and 1".into()));
        }
        if routing.max_attempts == 0 {
            return Err(Error::Configuration("routing.max-attempts must be at least 1".into()));
        }
        if !(0.0..=1.0).contains(&self.banked_resets.before_expiry_above) {
            return Err(Error::Configuration("banked-resets.before-expiry-above must be between 0 and 1".into()));
        }
        for (name, version) in [
            ("clients.codex-version", &self.clients.codex_version),
            ("clients.claude-code-version", &self.clients.claude_code_version),
        ] {
            if let Some(version) = version
                && !(version.split('.').count() == 3
                    && version
                        .split('.')
                        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())))
            {
                return Err(Error::Configuration(format!("{name} must be a version such as 1.2.3")));
            }
        }
        let mut keys = std::collections::HashSet::new();
        for (name, key) in &self.clients.keys {
            if name.is_empty()
                || name.len() > 128
                || name.chars().any(char::is_control)
                || name == "anonymous"
                || key.expose().is_empty()
                || !keys.insert(key.expose())
            {
                return Err(Error::Configuration(
                    "clients.keys needs nonempty names other than \"anonymous\" and distinct, nonempty keys".into(),
                ));
            }
        }
        if self.accounts.values().any(|account| !(account.weight > 0.0 && account.weight.is_finite())) {
            return Err(Error::Configuration("accounts.<name>.weight must be a positive number".into()));
        }
        Ok(())
    }

    /// Reads the file, or returns the defaults when it does not exist.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error.into()),
        };
        Self::parse(&text).map_err(|error| match error {
            Error::Configuration(message) => Error::Configuration(format!("{}: {message}", path.display())),
            error => error,
        })
    }

    /// Writes a file with the default settings when none exists, so they are there to edit. Returns whether it wrote
    /// one.
    pub fn create_default(path: &Path) -> Result<bool> {
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let text = DEFAULT_FILE
            .replace("{codex}", crate::providers::CODEX_VERSION)
            .replace("{claude}", crate::providers::CLAUDE_CODE_VERSION);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // It may hold client keys.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(path) {
            Ok(mut file) => {
                std::io::Write::write_all(&mut file, text.as_bytes())?;
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Gives each saved account a section with the default settings, and removes the sections of accounts that are
    /// gone. Only those sections change; the rest of the file keeps its text, comments included. Returns the names
    /// added and removed.
    pub fn sync_accounts(path: &Path, names: &[String]) -> Result<(Vec<String>, Vec<String>)> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
            Err(error) => return Err(error.into()),
        };
        let mut document: toml_edit::DocumentMut = text.parse().map_err(|error: toml_edit::TomlError| {
            // Parser Display includes the source line, which can contain a client key.
            let position = error.span().map_or(String::new(), |span| {
                let before = text.get(..span.start).unwrap_or_default();
                let line = before.bytes().filter(|byte| *byte == b'\n').count() + 1;
                let column = before.rsplit('\n').next().unwrap_or_default().chars().count() + 1;
                format!(" at line {line}, column {column}")
            });
            Error::Configuration(format!("{}: invalid TOML{position}", path.display()))
        })?;
        let accounts = document.entry("accounts").or_insert_with(|| {
            let mut table = toml_edit::Table::new();
            table.set_implicit(true);
            toml_edit::Item::Table(table)
        });
        let accounts = accounts
            .as_table_mut()
            .ok_or_else(|| Error::Configuration(format!("{}: accounts must be a table", path.display())))?;
        let removed =
            accounts.iter().map(|(name, _)| name.to_string()).filter(|name| !names.contains(name)).collect::<Vec<_>>();
        for name in &removed {
            accounts.remove(name);
        }
        let added = names.iter().filter(|name| !accounts.contains_key(name)).cloned().collect::<Vec<_>>();
        for name in &added {
            let mut table = toml_edit::Table::new();
            table.insert("weight", toml_edit::value(1));
            table.insert("disabled", toml_edit::value(false));
            accounts.insert(name, toml_edit::Item::Table(table));
        }
        if added.is_empty() && removed.is_empty() {
            return Ok((added, removed));
        }
        // The note stays above whichever account section comes first.
        let note =
            |table: &toml_edit::Table| table.decor().prefix().and_then(|prefix| prefix.as_str()) == Some(ACCOUNTS_NOTE);
        for (_, item) in accounts.iter_mut() {
            if let Some(table) = item.as_table_mut().filter(|table| note(table)) {
                table.decor_mut().set_prefix("\n");
            }
        }
        let first = accounts
            .iter_mut()
            .filter_map(|(_, item)| item.as_table_mut())
            .min_by_key(|table| (table.position().is_none(), table.position()));
        if let Some(table) =
            first.filter(|table| table.decor().prefix().and_then(|p| p.as_str()).is_none_or(|p| p.trim().is_empty()))
        {
            table.decor_mut().set_prefix(ACCOUNTS_NOTE);
        }
        let dir = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        // The file keeps the permissions it had, rather than a temporary file's.
        temp.as_file().set_permissions(std::fs::metadata(path)?.permissions())?;
        std::io::Write::write_all(&mut temp, document.to_string().as_bytes())?;
        temp.persist(path).map_err(|error| error.error)?;
        Ok((added, removed))
    }

    pub fn account(&self, name: &str) -> AccountConfig {
        self.accounts.get(name).cloned().unwrap_or_default()
    }
}

/// Where `up` listens and what it logs. Both apply when `up` starts.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Server {
    pub listen: std::net::SocketAddr,
    /// How much proxi logs: `off`, `error`, `warn`, `info`, `debug`, or `trace`. Logs show which account served each
    /// request and why one was skipped. Anything with `=` or `,` is a full `tracing` filter, for logs from libraries.
    pub log: String,
}

impl Server {
    /// The log filter. A plain level applies to proxi; libraries log only warnings and errors.
    pub fn filter(&self) -> Result<tracing_subscriber::EnvFilter> {
        let log = self.log.trim();
        let directives = if log.contains(['=', ',']) {
            log.to_string()
        } else if LEVELS.contains(&log.to_ascii_lowercase().as_str()) {
            format!("proxi={log},warn")
        } else {
            return Err(Error::Configuration(format!("server.log must be one of {}", LEVELS.join(", "))));
        };
        tracing_subscriber::EnvFilter::try_new(directives)
            .map_err(|error| Error::Configuration(format!("server.log is not a log filter: {error}")))
    }
}

const LEVELS: [&str; 6] = ["off", "error", "warn", "info", "debug", "trace"];

impl Default for Server {
    fn default() -> Self {
        Self { listen: std::net::SocketAddr::from(([127, 0, 0, 1], 7769)), log: "info".into() }
    }
}

/// The client versions proxi presents as to subscription upstreams, and the keys clients use to reach proxi. ChatGPT
/// lists only the models the Codex version may use. Without a version setting, each provider's built-in version is
/// used.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Clients {
    pub codex_version: Option<String>,
    pub claude_code_version: Option<String>,
    /// The keys clients may send, by client name. Requests are logged under the name of the key they used.
    pub keys: std::collections::BTreeMap<String, crate::auth::Secret>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Observability {
    pub capture_content: bool,
    pub retention_days: u32,
    pub max_requests: u32,
    /// Only these peers may supply X-Forwarded-For. Direct LAN and Tailscale clients need no entry.
    pub trusted_proxies: Vec<ipnet::IpNet>,
}

impl Default for Observability {
    fn default() -> Self {
        Self { capture_content: false, retention_days: 30, max_requests: 100_000, trusted_proxies: vec![] }
    }
}

/// The file [`Config::create_default`] writes. Its values are the defaults.
const DEFAULT_FILE: &str = r#"# proxi settings. Every setting is optional; removing one uses its default.

dashboard-password = "" # set a password to enable dashboard sign-in

[server]
listen = "127.0.0.1:7769"  # address for `up` and `doctor`; outside loopback needs a client key and serves the dashboard too
log = "info"               # off | error | warn | info | debug | trace

[routing]
strategy = "use-expiring"  # use-expiring | balanced | fill-first | round-robin
avoid-above = 0.90         # new sessions avoid an account past this much of any limit
weekly-pacing = true       # rank lower an account using its week faster than the week passes
extra-usage = "never"      # never | fallback: Claude extra usage and ChatGPT credits
api-keys = "fallback"      # fallback | off
max-attempts = 3           # accounts one request tries, counted separately for subscriptions and API keys

[banked-resets]
redeem = "off"                         # off | when-exhausted
redeem-if-reset-farther-than = "24h"
before-expiry-above = 0.70             # spend a reset expiring within a day once this full
remind = true                          # log available resets daily

[clients]
# codex-version = "{codex}"        # ChatGPT lists only the models this Codex version may use
# claude-code-version = "{claude}"  # for requests proxi sends as Claude Code. Unset, the built-in version applies.

# Keys clients send as `Authorization: Bearer` or `x-api-key`, by client name. Without any, only this machine is served.
# [clients.keys]
# laptop = "choose-a-long-random-key"

[observability]
capture-content = false
retention-days = 30
max-requests = 100000
trusted-proxies = []  # CIDRs of reverse proxies, or 127.0.0.1/32 for `tailscale serve`, allowed to set X-Forwarded-For
"#;

/// Written above the first account section.
const ACCOUNTS_NOTE: &str = "
# Each saved account has a section, named as in `proxi doctor`. Removing the account removes it.
#   weight = 4       relative plan size, such as Max 20x next to Max 5x
#   order = 1        position for fill-first
#   disabled = true  kept but not used
";

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Routing {
    /// How a new session picks among accounts that can serve it.
    pub strategy: Strategy,
    /// A new session avoids an account with any usage window filled past this fraction, while another has room.
    pub avoid_above: f64,
    /// Ranks lower an account that has used more of its longest window than the time that has passed in it.
    pub weekly_pacing: bool,
    /// Whether an account whose plan limit is used up may run on paid extra usage: Claude extra usage, or
    /// ChatGPT credits.
    pub extra_usage: ExtraUsage,
    /// Whether API keys serve requests when subscriptions cannot.
    pub api_keys: ApiKeys,
    /// How many accounts one request tries in each tier, so refusing subscriptions still leave API keys a turn.
    pub max_attempts: usize,
}

impl Default for Routing {
    fn default() -> Self {
        Self {
            strategy: Strategy::UseExpiring,
            avoid_above: 0.9,
            weekly_pacing: true,
            extra_usage: ExtraUsage::Never,
            api_keys: ApiKeys::Fallback,
            max_attempts: 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    /// Takes turns.
    RoundRobin,
    /// Prefers the account with the most room left, so usage stays even.
    Balanced,
    /// Prefers the account whose unused capacity resets soonest, since it is lost at the reset.
    #[default]
    UseExpiring,
    /// Uses accounts in their configured order, moving on as each fills up.
    FillFirst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExtraUsage {
    /// An account with a used-up limit waits for its reset.
    #[default]
    Never,
    /// Only when no other subscription has room.
    Fallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApiKeys {
    /// Only when no subscription can answer.
    #[default]
    Fallback,
    Off,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct BankedResets {
    /// Whether proxi spends a banked reset by itself.
    pub redeem: Redeem,
    /// A used-up account is reset only when its own reset is further away than this.
    #[serde(deserialize_with = "duration")]
    pub redeem_if_reset_farther_than: Duration,
    /// A reset that would expire within a day is spent once the account has used this much. 0 turns this off.
    pub before_expiry_above: f64,
    /// Logs reminders for resets proxi keeps.
    pub remind: bool,
}

impl Default for BankedResets {
    fn default() -> Self {
        Self {
            redeem: Redeem::Off,
            redeem_if_reset_farther_than: Duration::from_secs(24 * 3600),
            before_expiry_above: 0.7,
            remind: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Redeem {
    #[default]
    Off,
    /// When the account is used up and no other subscription has room.
    WhenExhausted,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct AccountConfig {
    /// Relative capacity, such as 4 for a Max 20x plan next to a Max 5x plan. Usage is reported as a fraction of
    /// each plan, so this tells plans apart.
    pub weight: f64,
    /// Position for `fill-first`. Lower comes first. Accounts without one follow, by name.
    pub order: Option<i64>,
    /// The account is kept but not used.
    pub disabled: bool,
}

impl Default for AccountConfig {
    fn default() -> Self {
        Self { weight: 1.0, order: None, disabled: false }
    }
}

/// `90s`, `30m`, `24h`, or `2d`.
fn duration<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Duration, D::Error> {
    let text = String::deserialize(deserializer)?;
    let text = text.trim();
    let (number, unit) = text.split_at(text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len()));
    let number: u64 = number.parse().map_err(|_| serde::de::Error::custom(format!("invalid duration {text:?}")))?;
    let seconds = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return Err(serde::de::Error::custom(format!("duration {text:?} needs a unit: s, m, h, or d"))),
    };
    Ok(Duration::from_secs(number.saturating_mul(seconds)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_created_file_holds_the_defaults_and_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("home").join("config.toml");
        assert!(Config::create_default(&path).unwrap());
        // The client versions are written as comments, so a new proxi build applies its own.
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(&format!("# codex-version = \"{}\"", crate::providers::CODEX_VERSION)));
        assert!(text.contains(&format!("# claude-code-version = \"{}\"", crate::providers::CLAUDE_CODE_VERSION)));
        let written = Config::load(&path).unwrap();
        assert_eq!(format!("{written:?}"), format!("{:?}", Config::default()));
        std::fs::write(&path, "[routing]\nstrategy = \"balanced\"\n").unwrap();
        assert!(!Config::create_default(&path).unwrap());
        assert_eq!(Config::load(&path).unwrap().routing.strategy, Strategy::Balanced);
    }

    #[test]
    fn account_sections_follow_the_saved_accounts_and_keep_the_rest_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# my notes\n[routing]\nstrategy = \"fill-first\"  # chosen on purpose\n\n[accounts.max]\nweight = 4 # 20x\n\n[accounts.gone]\nweight = 2\n",
        )
        .unwrap();
        let names = ["chatgpt".to_string(), "max".to_string()];
        let (added, removed) = Config::sync_accounts(&path, &names).unwrap();
        assert_eq!((added, removed), (vec!["chatgpt".to_string()], vec!["gone".to_string()]));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# my notes\n[routing]\nstrategy = \"fill-first\"  # chosen on purpose\n"), "{text}");
        assert!(text.contains("[accounts.max]\nweight = 4 # 20x\n"), "{text}");
        assert!(text.contains("[accounts.chatgpt]\nweight = 1\ndisabled = false\n"), "{text}");
        assert!(!text.contains("gone"), "{text}");
        let config = Config::load(&path).unwrap();
        assert_eq!(config.account("max").weight, 4.0);
        assert_eq!(config.account("chatgpt").weight, 1.0);
        // Nothing to change leaves the file untouched.
        assert_eq!(Config::sync_accounts(&path, &names).unwrap(), (vec![], vec![]));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        // The note on account sections stays above the first one as accounts come and go.
        let path = dir.path().join("fresh.toml");
        std::fs::write(&path, "[routing]\n").unwrap();
        Config::sync_accounts(&path, &["a".to_string(), "b".to_string()]).unwrap();
        Config::sync_accounts(&path, &["b".to_string(), "c".to_string()]).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("Each saved account").count(), 1, "{text}");
        let note = text.find("Each saved account").unwrap();
        assert!(
            note < text.find("[accounts.b]").unwrap()
                && text.find("[accounts.b]").unwrap() < text.find("[accounts.c]").unwrap(),
            "{text}"
        );
    }

    #[test]
    fn an_empty_file_is_the_defaults_and_settings_are_checked() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config.routing.strategy, Strategy::UseExpiring);
        assert_eq!(config.banked_resets.redeem, Redeem::Off);
        let config: Config = toml::from_str(
            "[routing]\nstrategy = \"fill-first\"\n[banked-resets]\nredeem = \"when-exhausted\"\n\
             redeem-if-reset-farther-than = \"2d\"\n[accounts.max]\nweight = 4\norder = 1\n",
        )
        .unwrap();
        assert_eq!(config.routing.strategy, Strategy::FillFirst);
        assert_eq!(config.banked_resets.redeem_if_reset_farther_than, Duration::from_secs(2 * 86_400));
        assert_eq!(config.account("max").weight, 4.0);
        assert_eq!(config.account("other").weight, 1.0);
        assert!(toml::from_str::<Config>("[routing]\nstratgy = \"balanced\"\n").is_err());
        assert!(toml::from_str::<Config>("[banked-resets]\nredeem-if-reset-farther-than = \"24\"\n").is_err());
    }

    #[test]
    fn a_log_level_applies_to_proxi_and_a_full_filter_is_kept() {
        let filter =
            |log: &str| Server { log: log.into(), ..Server::default() }.filter().map(|filter| filter.to_string());
        assert_eq!(filter("debug").unwrap(), "proxi=debug,warn");
        assert_eq!(filter(" WARN ").unwrap(), "proxi=warn,warn");
        assert_eq!(filter("proxi=trace,wreq=debug").unwrap(), "proxi=trace,wreq=debug");
        assert!(filter("verbose").unwrap_err().to_string().contains("off, error, warn, info, debug, trace"));
        assert!(filter("proxi=loud").is_err());
    }
}
