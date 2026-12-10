//! A native client's own credential file: Codex's `auth.json` or Claude Code's `.credentials.json`.
//!
//! Refresh tokens are single use, so two copies of one login sign each other out: whichever refreshes first leaves
//! the other with a spent token. Both clients already share their file between their own processes. Before
//! refreshing they read it again and adopt tokens another process wrote, and Claude Code also takes a lock. An
//! account imported from such a file stays linked to it and takes part the same way: proxi adopts tokens the client
//! refreshed, refreshes under the client's lock, and writes what it gets back into the file.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::auth::{Credentials, Issued, Secret};
use crate::providers::Provider;
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Format {
    /// `~/.codex/auth.json`: tokens under `tokens`, and `last_refresh`.
    Codex,
    /// `~/.claude/.credentials.json`: tokens under `claudeAiOauth`, with times in milliseconds.
    ClaudeCode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub path: PathBuf,
    pub format: Format,
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

/// A typed path, with a leading `~` meaning the home directory.
pub fn expand(path: &str) -> PathBuf {
    let path = path.trim();
    match (path.strip_prefix("~/"), home()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

impl Format {
    /// Where the client keeps its login on this machine.
    pub fn default_path(self) -> Option<PathBuf> {
        let (variable, dir, file) = match self {
            Self::Codex => ("CODEX_HOME", ".codex", "auth.json"),
            Self::ClaudeCode => ("CLAUDE_CONFIG_DIR", ".claude", ".credentials.json"),
        };
        let dir = std::env::var_os(variable)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| Some(home()?.join(dir)))?;
        Some(dir.join(file))
    }
}

/// How a linked file relates to the tokens proxi holds.
pub enum Reading {
    /// The file no longer holds a login, such as after the client signed out.
    Missing,
    /// The file holds the same login proxi has, or an older one.
    Same(Credentials),
    /// The client refreshed: the file holds newer tokens.
    Newer(Credentials),
    /// The file now holds a different account's login.
    OtherAccount,
}

impl Link {
    /// The link for an imported file in a native client's format. Other files, such as CLIProxyAPI's, are copies.
    pub fn detect(path: &Path, value: &Value) -> Option<Self> {
        let format = if value["claudeAiOauth"].is_object() {
            Format::ClaudeCode
        } else if value["tokens"].is_object() {
            Format::Codex
        } else {
            return None;
        };
        Some(Self { path: std::fs::canonicalize(path).ok()?, format })
    }

    /// Fills in the account a Claude Code login belongs to, which Claude Code keeps in `.claude.json` rather than
    /// beside the tokens: in the configuration directory when `CLAUDE_CONFIG_DIR` moves it, otherwise in the home
    /// directory next to `.claude`.
    pub fn identify(&self, credentials: &mut Credentials) {
        if self.format != Format::ClaudeCode || credentials.account_id.is_some() {
            return;
        }
        let Some(dir) = self.path.parent() else { return };
        let mut configs = vec![dir.join(".claude.json")];
        if dir.file_name().is_some_and(|name| name == ".claude") {
            configs.extend(dir.parent().map(|home| home.join(".claude.json")));
        }
        let account = configs.into_iter().find_map(|path| {
            let mut value: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
            value["oauthAccount"]["accountUuid"].is_string().then(|| value["oauthAccount"].take())
        });
        if let Some(account) = account {
            credentials.account_id = account["accountUuid"].as_str().map(String::from);
            credentials.email = credentials.email.take().or_else(|| account["emailAddress"].as_str().map(String::from));
        }
    }

    pub fn client(&self) -> &'static str {
        match self.format {
            Format::Codex => "Codex",
            Format::ClaudeCode => "Claude Code",
        }
    }

    /// Compares the file's tokens with `known`, the tokens proxi holds. Details proxi learned that the file lacks,
    /// such as the account's email, are kept. The file's scopes are carried for the next refresh.
    pub fn read(&self, provider: &dyn Provider, known: &Credentials) -> Result<Reading> {
        let value = match std::fs::read(&self.path) {
            Ok(raw) => serde_json::from_slice::<Value>(&raw)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Reading::Missing),
            Err(error) => return Err(error.into()),
        };
        let holds = match self.format {
            Format::Codex => value["tokens"]["refresh_token"].is_string(),
            Format::ClaudeCode => value["claudeAiOauth"]["refreshToken"].is_string(),
        };
        if !holds {
            return Ok(Reading::Missing);
        }
        let mut native = provider.import_credentials(value.clone())?;
        self.identify(&mut native);
        if matches!((&native.account_id, &known.account_id), (Some(native), Some(known)) if native != known) {
            return Ok(Reading::OtherAccount);
        }
        native.account_id = native.account_id.or_else(|| known.account_id.clone());
        native.email = native.email.or_else(|| known.email.clone());
        native.device_id = known.device_id.clone().or(native.device_id);
        if self.format == Format::ClaudeCode {
            let scopes = value["claudeAiOauth"]["scopes"]
                .as_array()
                .map(|scopes| scopes.iter().filter_map(Value::as_str).map(String::from).collect());
            native.issued = Some(Issued { scopes, ..Issued::default() });
        }
        let token =
            |credentials: &Credentials| credentials.refresh_token.as_ref().map(Secret::expose).map(String::from);
        let same = token(&native) == token(known) && native.access_token.expose() == known.access_token.expose();
        // Claude Code keeps expiry in milliseconds, so compare at that precision: the client's tokens issued in the
        // same millisecond as proxi's are not older.
        let millis = |credentials: &Credentials| credentials.expires_at.map(|time| time.timestamp_millis());
        let older = millis(&native).zip(millis(known)).is_some_and(|(native, known)| native < known);
        Ok(if same || older { Reading::Same(native) } else { Reading::Newer(native) })
    }

    /// Writes refreshed tokens into the file in the client's own format, keeping everything else in it. The file is
    /// replaced only while it still holds `spent`, the refresh token it held when proxi read it before refreshing.
    /// Otherwise the client wrote a login of its own since, perhaps another account's, and the file is left alone.
    /// Returns whether it wrote.
    pub fn write(&self, credentials: &Credentials, spent: &str) -> Result<bool> {
        let mut value: Value = serde_json::from_slice(&std::fs::read(&self.path)?)?;
        let held = match self.format {
            Format::Codex => &value["tokens"]["refresh_token"],
            Format::ClaudeCode => &value["claudeAiOauth"]["refreshToken"],
        };
        if held.as_str() != Some(spent) {
            return Ok(false);
        }
        let issued = credentials.issued.clone().unwrap_or_default();
        let millis = |time: DateTime<Utc>| Value::from(time.timestamp_millis());
        match self.format {
            Format::Codex => {
                let tokens = &mut value["tokens"];
                tokens["access_token"] = credentials.access_token.expose().into();
                if let Some(refresh) = &credentials.refresh_token {
                    tokens["refresh_token"] = refresh.expose().into();
                }
                if let Some(id_token) = &issued.id_token {
                    tokens["id_token"] = id_token.expose().into();
                }
                // Codex refreshes on its own once this is eight days old.
                value["last_refresh"] = Utc::now().to_rfc3339_opts(SecondsFormat::AutoSi, true).into();
            }
            Format::ClaudeCode => {
                let tokens = &mut value["claudeAiOauth"];
                tokens["accessToken"] = credentials.access_token.expose().into();
                if let Some(refresh) = &credentials.refresh_token {
                    tokens["refreshToken"] = refresh.expose().into();
                }
                if let Some(expiry) = credentials.expires_at {
                    tokens["expiresAt"] = millis(expiry);
                }
                if let Some(expiry) = issued.refresh_expires_at {
                    tokens["refreshTokenExpiresAt"] = millis(expiry);
                }
                if let Some(scopes) = issued.scopes.filter(|scopes| !scopes.is_empty()) {
                    tokens["scopes"] = scopes.into();
                }
            }
        }
        let dir = self.path.parent().ok_or_else(|| Error::Configuration("linked file has no directory".into()))?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            temp.as_file().set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        std::io::Write::write_all(&mut temp, &serde_json::to_vec_pretty(&value)?)?;
        temp.as_file().sync_all()?;
        temp.persist(&self.path).map_err(|error| error.error)?;
        Ok(true)
    }

    /// The client's refresh lock, held while proxi refreshes, so the two never spend one refresh token. Codex has
    /// no lock between processes and relies on reading the file again, which [`Self::read`] does.
    pub fn lock(&self) -> Result<Lock> {
        let mut lock = Lock { held: Default::default(), heartbeat: None };
        if self.format != Format::ClaudeCode {
            return Ok(lock);
        }
        // Claude Code takes `.oauth_refresh.lock` in its directory, then the older `<directory>.lock`.
        let dir = self.path.parent().ok_or_else(|| Error::Configuration("linked file has no directory".into()))?;
        let dir = std::fs::canonicalize(dir)?;
        let legacy = PathBuf::from(format!("{}.lock", dir.display()));
        for path in [dir.join(".oauth_refresh.lock"), legacy] {
            let modified = acquire(&path)?;
            lock.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(Held { path, modified });
        }
        lock.start();
        Ok(lock)
    }
}

/// `proper-lockfile` locks, as Claude Code uses: directories, held while they exist. A holder touches its lock every
/// five seconds, so one untouched for a minute is left from a holder that died, and another process may take it.
const STALE: Duration = Duration::from_secs(60);
const UPDATE: Duration = Duration::from_secs(5);

/// Held lock directories, touched every `UPDATE` while held and removed when dropped.
pub struct Lock {
    held: std::sync::Arc<std::sync::Mutex<Vec<Held>>>,
    heartbeat: Option<(std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>)>,
}

/// A lock directory and the modification time proxi last gave it. A different time means another process took the
/// lock over after it looked stale, and it is no longer proxi's to touch or remove.
struct Held {
    path: PathBuf,
    modified: SystemTime,
}

impl Lock {
    /// Touches the held directories until the lock is dropped, as `proper-lockfile` does.
    fn start(&mut self) {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let held = self.held.clone();
        let thread = std::thread::spawn(move || {
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(UPDATE) {
                held.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain_mut(touch);
            }
        });
        self.heartbeat = Some((stop, thread));
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.heartbeat.take() {
            drop(stop);
            let _ = thread.join();
        }
        for held in self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().rev() {
            if modified(&held.path).is_ok_and(|time| time == held.modified) {
                let _ = std::fs::remove_dir(&held.path);
            }
        }
    }
}

fn modified(path: &Path) -> std::io::Result<SystemTime> {
    std::fs::metadata(path)?.modified()
}

/// Gives a held lock a fresh modification time. Returns false once the lock is no longer proxi's.
fn touch(held: &mut Held) -> bool {
    if !modified(&held.path).is_ok_and(|time| time == held.modified) {
        tracing::warn!("{} was taken over by another process while proxi held it", held.path.display());
        return false;
    }
    let touched =
        open_dir(&held.path).and_then(|dir| dir.set_modified(SystemTime::now())).and_then(|()| modified(&held.path));
    match touched {
        Ok(time) => held.modified = time,
        Err(error) => tracing::warn!("could not touch {}: {error}", held.path.display()),
    }
    true
}

fn open_dir(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        // Windows opens a directory only with FILE_FLAG_BACKUP_SEMANTICS.
        use std::os::windows::fs::OpenOptionsExt;
        options.write(true).custom_flags(0x0200_0000);
    }
    options.open(path)
}

/// Takes a lock directory, waiting for a live holder and breaking a stale one. Returns its modification time.
fn acquire(path: &Path) -> Result<SystemTime> {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        match std::fs::create_dir(path) {
            Ok(()) => return Ok(modified(path)?),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if modified(path).is_ok_and(|time| time.elapsed().is_ok_and(|age| age > STALE)) {
                    let _ = std::fs::remove_dir(path);
                    continue;
                }
                if std::time::Instant::now() > deadline {
                    return Err(Error::Authentication(format!(
                        "{} is held by another process that is refreshing the login",
                        path.display()
                    )));
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(error) => return Err(error.into()),
        }
    }
}
