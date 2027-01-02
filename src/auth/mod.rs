//! Accounts are stored one file each. An account imported from Codex's or Claude Code's own credential file stays
//! linked to it, so the two share one login (see [`native`]). Other imports are copies.

pub mod native;
pub mod oauth;

use std::fmt;
use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;
use tracing::Instrument;

use crate::providers::Provider;
use crate::{Error, Result};

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Credentials {
    pub access_token: Secret,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Google Cloud project assigned to this OAuth account by Code Assist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    /// The OAuth client that issued this grant, when the provider has more than one. Refreshes must name it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// Google's account track when it is not the consumer one. Only an imported credential file can name it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_track: Option<String>,
    /// When the tokens were issued, if known. See [`Credentials::due`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refreshed_at: Option<DateTime<Utc>>,
    /// What the token endpoint said beyond the tokens, kept only in memory. A linked account writes it to its
    /// client's file.
    #[serde(default, skip_serializing_if = "Issued::is_unsaved")]
    pub issued: Option<Issued>,
}

/// Token endpoint details a native client stores beside the tokens. Only `earliest_refresh_at` is saved.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Issued {
    /// ChatGPT's identity token, which Codex reads for the plan and email.
    #[serde(skip)]
    pub id_token: Option<Secret>,
    /// The granted scopes. A refresh asks for these, so it does not narrow what the client was granted.
    #[serde(skip)]
    pub scopes: Option<Vec<String>>,
    #[serde(skip)]
    pub refresh_expires_at: Option<DateTime<Utc>>,
    /// The earliest time the token endpoint wants the next refresh. Sign in with ChatGPT reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest_refresh_at: Option<DateTime<Utc>>,
}

impl Issued {
    fn is_unsaved(issued: &Option<Self>) -> bool {
        issued.as_ref().is_none_or(|issued| issued.earliest_refresh_at.is_none())
    }
}

impl Credentials {
    /// An API key is stored as a bearer secret that never expires or refreshes.
    pub fn api_key(key: &str) -> Result<Self> {
        let key = key.trim();
        if key.is_empty() || key.len() > 4096 || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(Error::Authentication("API keys must be nonempty printable ASCII without spaces".into()));
        }
        Ok(Self { access_token: Secret::new(key), ..Self::default() })
    }

    pub fn validate(&self) -> Result<()> {
        if self.access_token.expose().trim().is_empty()
            && self.refresh_token.as_ref().is_none_or(|token| token.expose().trim().is_empty())
        {
            return Err(Error::Authentication("credential file contains no subscription tokens".into()));
        }
        Ok(())
    }

    /// Whether the access token can still be sent: present and not past its expiry.
    pub fn works(&self) -> bool {
        !self.access_token.expose().is_empty() && self.expires_at.is_none_or(|expiry| expiry > Utc::now())
    }

    /// Whether a background refresh that keeps `lead` ahead of expiry is due. A server can cap a new token's life, so
    /// that a refresh leaves it inside the lead. Refreshing it again at once would only rotate the refresh token, so
    /// the next refresh waits for half of the life it had left. Reference: CLIProxyAPI 91168178, expiryRefreshDue.
    pub(crate) fn due(&self, lead: std::time::Duration) -> bool {
        let Some(expiry) = self.expires_at.filter(|_| self.refresh_token.is_some()) else { return false };
        let lead = Duration::from_std(lead).unwrap_or(Duration::days(365));
        let due = match self.refreshed_at {
            Some(last) if last < expiry && expiry - lead <= last => {
                let left = expiry - last;
                last + (left / 2).max(Duration::seconds(30)).min(left)
            }
            _ => expiry - lead,
        };
        due <= Utc::now()
    }

    pub fn needs_refresh(&self) -> bool {
        self.access_token.expose().is_empty()
            || self.expires_at.is_some_and(|expiry| expiry <= Utc::now() + Duration::minutes(5))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountRecord {
    pub version: u8,
    pub id: String,
    pub provider: String,
    pub credentials: Credentials,
    /// The native client file this account shares its login with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<crate::auth::native::Link>,
}

#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn directory(&self) -> &Path {
        &self.dir
    }

    pub fn import(&self, provider: &dyn Provider, source: &Path, name: Option<&str>) -> Result<AccountRecord> {
        let (credentials, link) = read_login(provider, source)?;
        let id = name.map(String::from).unwrap_or_else(|| self.available_name(provider.id()));
        validate_name(&id)?;
        self.refuse_held(provider.id(), &credentials, link.as_ref())?;
        let account = AccountRecord { version: 1, id, provider: provider.id().into(), credentials, link };
        self.write(&account, false)?;
        Ok(account)
    }

    /// Refuses a login some saved account already holds, because two copies of one login would sign each other out
    /// and count one account's limits twice. Imports and sign-ins both check this before saving.
    pub fn refuse_held(
        &self,
        provider: &str,
        credentials: &Credentials,
        link: Option<&crate::auth::native::Link>,
    ) -> Result<()> {
        match self.holding(provider, credentials, link)? {
            Some(account) => Err(Error::InvalidRequest(format!("this login is already saved as {}", account.id))),
            None => Ok(()),
        }
    }

    /// The saved account that holds the same login: one sharing the same client file, the same tokens or API key,
    /// or the same account at the same provider. ChatGPT workspace members share an account ID, so a differing
    /// email keeps them apart.
    pub fn holding(
        &self,
        provider: &str,
        credentials: &Credentials,
        link: Option<&crate::auth::native::Link>,
    ) -> Result<Option<AccountRecord>> {
        let accounts = self.list()?;
        Ok(find_holding(&accounts, provider, credentials, link).cloned())
    }

    pub fn insert(&self, provider: &str, credentials: Credentials, name: Option<&str>) -> Result<AccountRecord> {
        credentials.validate()?;
        let id = name.map(String::from).unwrap_or_else(|| self.available_name(provider));
        validate_name(&id)?;
        let account = AccountRecord { version: 1, id, provider: provider.into(), credentials, link: None };
        self.write(&account, false)?;
        Ok(account)
    }

    /// The saved account a sign-in under this name would renew. An API key has no sign-in to renew, and a login shared
    /// with a native client is renewed there.
    pub fn renewable(&self, provider: &str, id: &str) -> Result<AccountRecord> {
        let record = self.read(id)?;
        if record.provider != provider || record.credentials.refresh_token.is_none() {
            return Err(Error::InvalidRequest(format!("{id} is already the name of another account")));
        }
        if let Some(link) = &record.link {
            return Err(Error::InvalidRequest(format!(
                "{id} shares its login with {}; sign in again there",
                link.client()
            )));
        }
        Ok(record)
    }

    /// Replaces a saved account's credentials after the user signed in to the same account again.
    pub fn renew(&self, provider: &str, id: &str, mut credentials: Credentials) -> Result<AccountRecord> {
        credentials.validate()?;
        // A refresh in flight would otherwise write its older tokens over these.
        let _lock = self.lock_file(id)?;
        let mut record = self.renewable(provider, id)?;
        if find_holding(std::slice::from_ref(&record), provider, &credentials, None).is_none() {
            return Err(Error::InvalidRequest(format!(
                "that sign-in is not the account saved as {id}; save it under another name"
            )));
        }
        // The account keeps presenting the device it always has.
        credentials.device_id = record.credentials.device_id.take().or(credentials.device_id);
        record.credentials = credentials;
        self.write(&record, true)?;
        Ok(record)
    }

    pub fn contains(&self, id: &str) -> bool {
        validate_name(id).is_ok() && self.path(id).exists()
    }

    /// The provider ID, or the first free `<provider>-<n>` after it.
    pub fn available_name(&self, provider: &str) -> String {
        std::iter::once(provider.to_string())
            .chain((2..).map(|number| format!("{provider}-{number}")))
            .find(|name| !self.contains(name))
            .expect("an unbounded sequence has a free name")
    }

    /// Account names from the store's file names, sorted. The files are not read.
    pub fn names(&self) -> Result<Vec<String>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(error) => return Err(error.into()),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_file() && entry.path().extension().is_some_and(|extension| extension == "json") {
                let name = entry
                    .path()
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .map(String::from)
                    .ok_or_else(|| Error::Configuration("invalid account filename".into()))?;
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }

    pub fn list(&self) -> Result<Vec<AccountRecord>> {
        self.names()?.iter().map(|name| self.read(name)).collect()
    }

    pub fn read(&self, id: &str) -> Result<AccountRecord> {
        validate_name(id)?;
        // Serde's message for a value of the wrong type quotes it, and here that can be a token.
        let record: AccountRecord = serde_json::from_slice(&std::fs::read(self.path(id))?).map_err(|error| {
            let (line, column) = (error.line(), error.column());
            Error::Configuration(format!("the account file is damaged at line {line} column {column}"))
        })?;
        if record.version != 1 || record.id != id {
            return Err(Error::Configuration(format!("unsupported or mismatched account record: {id}")));
        }
        record.credentials.validate()?;
        Ok(record)
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        validate_name(id)?;
        let path = self.path(id);
        if !path.exists() {
            return std::fs::remove_file(path).map_err(Into::into);
        }
        // Serialize with in-flight token refreshes so a finishing refresh cannot resurrect a deleted file.
        let _lock = self.lock_file(id)?;
        std::fs::remove_file(path)?;
        Ok(())
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn write(&self, record: &AccountRecord, replace: bool) -> Result<()> {
        validate_name(&record.id)?;
        if !self.dir.exists() {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(&self.dir)?;
        }
        let mut temp = tempfile::NamedTempFile::new_in(&self.dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            temp.as_file().set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        temp.write_all(&serde_json::to_vec_pretty(record)?)?;
        temp.as_file().sync_all()?;
        if replace {
            temp.persist(self.path(&record.id)).map_err(|error| error.error)?;
        } else {
            temp.persist_noclobber(self.path(&record.id)).map_err(|error| error.error)?;
        }
        #[cfg(unix)]
        File::open(&self.dir)?.sync_all()?;
        Ok(())
    }

    async fn read_async(&self, id: &str) -> Result<AccountRecord> {
        let store = self.clone();
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.read(&id))
            .await
            .map_err(|_| Error::Configuration("credential read task failed".into()))?
    }

    async fn replace_async(&self, record: AccountRecord, lock: &Arc<CredentialLock>) -> Result<()> {
        let store = self.clone();
        // Hold the file lock inside the blocking task so cancelling the async future cannot drop it before persist.
        let _lock = lock.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = _lock;
            // Never recreate an account file that was deleted while a refresh was in flight.
            if !store.path(&record.id).exists() {
                return Ok(());
            }
            store.write(&record, true)
        })
        .await
        .map_err(|_| Error::Configuration("credential write task failed".into()))?
    }

    fn lock_file(&self, id: &str) -> Result<CredentialLock> {
        validate_name(id)?;
        let path = self.dir.join(format!("{id}.lock"));
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        file.lock()?;
        Ok(CredentialLock(file))
    }

    async fn lock(&self, id: &str) -> Result<Arc<CredentialLock>> {
        validate_name(id)?;
        let store = self.clone();
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.lock_file(&id).map(Arc::new))
            .await
            .map_err(|_| Error::Configuration("credential lock task failed".into()))?
    }
}

struct CredentialLock(File);

impl Drop for CredentialLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// The same mutex serializes refresh and persistence. The file lock also covers other processes. Requests read
/// `current`, so a refresh does not hold up requests while the old token still works.
pub struct Account {
    pub id: String,
    pub provider: Arc<dyn Provider>,
    /// Serializes quota polling, including concurrent hub reads of the same account.
    pub(crate) reading_usage: Mutex<()>,
    record: Mutex<AccountRecord>,
    current: std::sync::RwLock<Credentials>,
    /// Until this time, a working token that still lacks details such as account identity is used as it is, so a
    /// failed lookup is not repeated for every request.
    lookup_retry: std::sync::Mutex<Option<std::time::Instant>>,
    /// An access token the upstream rejected where no refresh could follow, as after output began. The next request
    /// refreshes it.
    rejected: std::sync::Mutex<Option<String>>,
    /// The refresh token the token endpoint rejected for good, or one a refresh may have spent without a usable
    /// answer. Nothing sends it again; credentials with another refresh token, from a new sign-in or a linked
    /// client's refresh, are tried as usual. It is kept in memory only, so a restart tries the token once more:
    /// a rejected token is only rejected again, and one with an unknown outcome may still work.
    dead: std::sync::Mutex<Option<Spent>>,
    /// Counts the access tokens the account has used, so routing can tell when it has new credentials.
    generation: AtomicU64,
    /// Counts the logins the account has held: it changes when the refresh token or key changes outside proxi's own
    /// refresh, as when the user signs in again or a linked client does.
    logins: AtomicU64,
    store: Store,
}

impl Account {
    pub fn new(record: AccountRecord, provider: Arc<dyn Provider>, store: Store) -> Self {
        Self {
            id: record.id.clone(),
            provider,
            reading_usage: Mutex::new(()),
            current: std::sync::RwLock::new(record.credentials.clone()),
            record: Mutex::new(record),
            lookup_retry: std::sync::Mutex::new(None),
            rejected: std::sync::Mutex::new(None),
            dead: std::sync::Mutex::new(None),
            generation: AtomicU64::new(0),
            logins: AtomicU64::new(0),
            store,
        }
    }

    /// Changes whenever the account starts using another access token.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// Changes only when someone else changes the account's login. A refresh by proxi, which renews the access token
    /// and may rotate the refresh token, keeps it.
    pub fn login(&self) -> u64 {
        self.logins.load(Ordering::Relaxed)
    }

    /// Display identity without refreshing or exposing any credential values.
    pub(crate) fn identity(&self) -> (Option<String>, Option<String>) {
        let current = self.current.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        (current.email.clone(), current.account_id.clone())
    }

    /// Marks the token in use as rejected, so the next request refreshes it first. Returns false when the credentials
    /// cannot be refreshed, as with an API key.
    pub fn reject_current(&self) -> bool {
        let current = self.current.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        if current.refresh_token.is_none() {
            return false;
        }
        *self.rejected.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(current.access_token.expose().to_string());
        true
    }

    fn usable(&self, credentials: &Credentials, rejected: Option<&str>) -> bool {
        if rejected.is_some_and(|token| token == credentials.access_token.expose()) {
            return false;
        }
        if !self.provider.needs_credential_update(credentials) {
            return true;
        }
        let retry = *self.lookup_retry.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        !credentials.needs_refresh() && retry.is_some_and(|retry| retry > std::time::Instant::now())
    }

    /// Why `credentials` must not be refreshed again, when its refresh token is the latched one.
    fn spent(&self, credentials: &Credentials) -> Option<Error> {
        let dead = self.dead.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let spent = dead.as_ref()?;
        let token = credentials.refresh_token.as_ref()?;
        (token.expose() == spent.token)
            .then(|| if spent.rejected { oauth::dead_grant() } else { oauth::unknown_outcome() })
    }

    /// Makes `credentials` the ones requests use. `own` is set for tokens proxi just got from a refresh.
    fn publish(&self, credentials: &Credentials, own: bool) {
        fn secret(credentials: &Credentials) -> &str {
            credentials.refresh_token.as_ref().map_or(credentials.access_token.expose(), Secret::expose)
        }
        let mut current = self.current.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if current.access_token.expose() != credentials.access_token.expose() {
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
        if !own && secret(&current) != secret(credentials) {
            self.logins.fetch_add(1, Ordering::Relaxed);
        }
        *current = credentials.clone();
    }

    /// Takes credentials that changed on disk, as when the user signed in again in the linked client.
    pub async fn sync(&self) -> Result<()> {
        let mut record = self.record.lock().await;
        let file_lock = self.store.lock(&self.id).await?;
        *record = self.store.read_async(&self.id).await?;
        self.follow_link(&mut record, &file_lock).await;
        self.publish(&record.credentials, false);
        Ok(())
    }

    pub async fn credentials(self: &Arc<Self>, client: &wreq::Client, rejected: Option<&str>) -> Result<Credentials> {
        let marked = self.rejected.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let rejected = rejected.map(String::from).or(marked);
        let current = self.current.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if self.usable(&current, rejected.as_deref()) {
            return Ok(current);
        }
        let (account, client) = (self.clone(), client.clone());
        detached(async move { account.replace_rejected(&client, rejected.as_deref()).await }).await
    }

    async fn replace_rejected(&self, client: &wreq::Client, rejected: Option<&str>) -> Result<Credentials> {
        let mut record = self.record.lock().await;
        // Another request may have refreshed while this one waited.
        if self.usable(&record.credentials, rejected) {
            return Ok(record.credentials.clone());
        }
        // Read the owned file under its lock before deciding: another process may have rotated the refresh token.
        let file_lock = self.store.lock(&self.id).await?;
        *record = self.store.read_async(&self.id).await?;
        self.follow_link(&mut record, &file_lock).await;
        self.publish(&record.credentials, false);
        if self.usable(&record.credentials, rejected) {
            return Ok(record.credentials.clone());
        }
        let force = rejected.is_some_and(|token| token == record.credentials.access_token.expose());
        match self.refresh(&mut record, &file_lock, client, force).await {
            // A dead refresh token cannot renew the access token, but one that has not expired still works.
            // Reference: CLIProxyAPI 514d09f7, which keeps a valid access token available for inference.
            Err(error) if !force && oauth::is_spent(&error) && record.credentials.works() => {
                Ok(record.credentials.clone())
            }
            result => result,
        }
    }

    /// Whether the current refresh token is latched as spent or uncertain.
    pub(crate) fn is_spent(&self) -> bool {
        let current = self.current.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.spent(&current).is_some()
    }

    /// Whether requests will fail until someone signs in again: the token stopped working and nothing can renew it.
    pub(crate) fn needs_sign_in(&self) -> bool {
        let current = self.current.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        !current.works() && (current.refresh_token.is_none() || self.spent(&current).is_some())
    }

    /// Whether the current token is due for proactive renewal and its refresh token is not latched as spent.
    pub(crate) fn needs_renewal(&self, lead: std::time::Duration) -> bool {
        let current = self.current.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        current.due(lead) && self.spent(&current).is_none()
    }

    /// Refreshes a token that is [due](Credentials::due) under `lead`, so requests rarely wait for a refresh. Returns
    /// whether it refreshed.
    pub async fn renew(self: &Arc<Self>, client: &wreq::Client, lead: std::time::Duration) -> Result<bool> {
        let (account, client) = (self.clone(), client.clone());
        detached(async move { account.replace_due(&client, lead).await }).await
    }

    /// Waits for a refresh in progress, which ends with the new tokens saved.
    pub(crate) async fn settled(&self) {
        drop(self.record.lock().await);
    }

    async fn replace_due(&self, client: &wreq::Client, lead: std::time::Duration) -> Result<bool> {
        let mut record = self.record.lock().await;
        if !record.credentials.due(lead) {
            return Ok(false);
        }
        let file_lock = self.store.lock(&self.id).await?;
        *record = self.store.read_async(&self.id).await?;
        self.follow_link(&mut record, &file_lock).await;
        self.publish(&record.credentials, false);
        if !record.credentials.due(lead) {
            return Ok(false);
        }
        self.refresh(&mut record, &file_lock, client, true).await?;
        Ok(true)
    }

    /// Takes the tokens in the linked client's file when the client refreshed them, and its granted scopes for the
    /// next refresh. A file that cannot be read leaves the record as it is. Once the client signs in to another
    /// account, the two no longer share a login, so the account drops the link and keeps its own tokens.
    async fn follow_link(&self, record: &mut AccountRecord, file_lock: &Arc<CredentialLock>) -> Linked {
        let Some(link) = record.link.clone() else { return Linked::Apart };
        let (provider, known, reader) = (self.provider.clone(), record.credentials.clone(), link.clone());
        let reading = tokio::task::spawn_blocking(move || reader.read(provider.as_ref(), &known)).await;
        match reading {
            Ok(Ok(crate::auth::native::Reading::Newer(credentials))) => {
                tracing::info!(account = %self.id, "using the tokens {} refreshed", link.client());
                record.credentials = credentials;
                if let Err(error) = self.store.replace_async(record.clone(), file_lock).await {
                    tracing::warn!(account = %self.id, "could not save the adopted tokens: {error}");
                }
                Linked::Adopted
            }
            Ok(Ok(crate::auth::native::Reading::Same(native))) => {
                record.credentials.issued = native.issued;
                native.refresh_token.map_or(Linked::Apart, |token| Linked::Shared(token.expose().into()))
            }
            Ok(Ok(crate::auth::native::Reading::OtherAccount)) => {
                tracing::warn!(account = %self.id, "{} now holds another account; this one keeps its own login", link.path.display());
                record.link = None;
                if let Err(error) = self.store.replace_async(record.clone(), file_lock).await {
                    tracing::warn!(account = %self.id, "could not save the account without its link: {error}");
                }
                Linked::Apart
            }
            Ok(Ok(crate::auth::native::Reading::Missing)) => Linked::Apart,
            Ok(Err(error)) => {
                tracing::warn!(account = %self.id, "could not read {}: {error}", link.path.display());
                Linked::Unreadable
            }
            Err(_) => Linked::Unreadable,
        }
    }

    /// Spends the refresh token and persists the result. The caller holds both locks. A linked account refreshes
    /// under its client's lock, and only when the client has not just refreshed, then writes the tokens back while
    /// the file still holds this login.
    async fn refresh(
        &self,
        record: &mut AccountRecord,
        file_lock: &Arc<CredentialLock>,
        client: &wreq::Client,
        force: bool,
    ) -> Result<Credentials> {
        let mut shared = None;
        let _client_lock = match record.link.clone() {
            Some(link) => {
                let locking = link.clone();
                let lock = tokio::task::spawn_blocking(move || locking.lock())
                    .await
                    .map_err(|_| Error::Configuration("client lock task failed".into()))??;
                match self.follow_link(record, file_lock).await {
                    Linked::Adopted => {
                        self.publish(&record.credentials, false);
                        return Ok(record.credentials.clone());
                    }
                    Linked::Shared(token) => {
                        shared = Some(token);
                        Some(lock)
                    }
                    Linked::Apart => None,
                    // The file may hold tokens the client has just refreshed, and it could not take new ones
                    // from proxi. Spending the shared refresh token now could sign the client out, so the
                    // refresh waits until the file can be read. This is proxi's own rule: CLIProxyAPI keeps
                    // copies and has no shared file.
                    Linked::Unreadable => {
                        return Err(Error::Configuration(format!(
                            "{} cannot be read, so the login shared with {} is not refreshed",
                            link.path.display(),
                            link.client()
                        )));
                    }
                }
            }
            None => None,
        };
        if let Some(error) = self.spent(&record.credentials) {
            return Err(error);
        }
        let refreshed = self.provider.refresh(client, &record.credentials, force).await;
        // Codex has no lock, so it may have spent the same token a moment earlier. Its new tokens are then in the file.
        if refreshed.is_err() && matches!(self.follow_link(record, file_lock).await, Linked::Adopted) {
            self.publish(&record.credentials, false);
            return Ok(record.credentials.clone());
        }
        if let Err(error) = &refreshed
            && oauth::is_spent(error)
            && let Some(token) = &record.credentials.refresh_token
        {
            let rejected = oauth::is_dead_grant(error);
            *self.dead.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(Spent { token: token.expose().into(), rejected });
            // Said once: until new credentials arrive, every later refresh is skipped without a message.
            if oauth::is_on_hold(error) {
                tracing::warn!(
                    account = %self.id,
                    "Anthropic has put this account on hold ({error}); proxi sends no more refreshes for it until new \
                     credentials arrive"
                );
            } else if rejected {
                tracing::warn!(
                    account = %self.id,
                    "the refresh token was rejected for good ({error}); sign in again with `proxi login`, or in the \
                     client this account is linked to. Until then proxi sends no more refreshes for it"
                );
            } else {
                tracing::warn!(
                    account = %self.id,
                    "a refresh may have spent the refresh token without a usable answer ({error}); proxi sends it no \
                     more. A newer token in the linked client's file is picked up; otherwise sign in again with \
                     `proxi login`"
                );
            }
            return Err(refreshed.unwrap_err());
        }
        let credentials =
            refreshed.inspect_err(|error| tracing::warn!(account = %self.id, "token refresh failed: {error}"))?;
        credentials.validate()?;
        if self.provider.needs_credential_update(&credentials) && !credentials.needs_refresh() {
            *self.lookup_retry.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(std::time::Instant::now() + std::time::Duration::from_secs(600));
        }
        if same_persisted(&record.credentials, &credentials) {
            return Ok(record.credentials.clone());
        }
        tracing::info!(account = %self.id, "token refreshed");
        let rotated = credentials.access_token.expose() != record.credentials.access_token.expose();
        record.credentials = credentials;
        self.publish(&record.credentials, true);
        // The old refresh token is spent now. A failed save must not keep the new one from the linked client, whose
        // file would be left with a token that signs it out.
        let saved = self.store.replace_async(record.clone(), file_lock).await;
        if let (Some(link), Some(spent)) = (record.link.clone(), shared)
            && rotated
        {
            let credentials = record.credentials.clone();
            let client = link.client();
            match tokio::task::spawn_blocking(move || link.write(&credentials, &spent)).await {
                Ok(Ok(true)) => {}
                // Codex has no lock, so it may have refreshed meanwhile. Its own login stays.
                Ok(Ok(false)) => {
                    tracing::warn!(account = %self.id, "{client} changed its login meanwhile; leaving it alone")
                }
                // The client's own copy now holds a spent refresh token, so it will ask to sign in again.
                Ok(Err(error)) => tracing::warn!(account = %self.id, "could not give {client} the new tokens: {error}"),
                Err(_) => tracing::warn!(account = %self.id, "could not give {client} the new tokens"),
            }
        }
        saved?;
        Ok(record.credentials.clone())
    }
}

/// Runs work that may refresh a token to its end, even when nobody waits for it any more. A request's future is dropped
/// when its client disconnects, and a refresh cut off between the provider's rotation and the save leaves the account,
/// and the client it shares its login with, holding a spent token.
async fn detached<T: Send + 'static>(work: impl Future<Output = Result<T>> + Send + 'static) -> Result<T> {
    tokio::spawn(work.in_current_span())
        .await
        .unwrap_or_else(|_| Err(Error::Configuration("the token refresh ended unexpectedly".into())))
}

/// Whether two credentials hold identical persisted fields, so an unchanged refresh skips disk writes.
fn same_persisted(a: &Credentials, b: &Credentials) -> bool {
    a.access_token.expose() == b.access_token.expose()
        && a.refresh_token.as_ref().map(Secret::expose) == b.refresh_token.as_ref().map(Secret::expose)
        && a.expires_at == b.expires_at
        && a.account_id == b.account_id
        && a.project_id == b.project_id
        && a.email == b.email
        && a.device_id == b.device_id
        && a.client_id == b.client_id
        && a.refreshed_at == b.refreshed_at
        && a.issued.as_ref().and_then(|issued| issued.earliest_refresh_at)
            == b.issued.as_ref().and_then(|issued| issued.earliest_refresh_at)
}

/// A refresh token that is not sent again.
struct Spent {
    token: String,
    /// The token endpoint rejected it, as opposed to a refresh whose outcome is unknown.
    rejected: bool,
}

/// What the linked client's file showed when the account read it.
enum Linked {
    /// The account has no link, or the file holds no login of this account's. It is left alone.
    Apart,
    /// The file could not be read, so what it holds is unknown.
    Unreadable,
    /// The client had refreshed, and the account took its tokens.
    Adopted,
    /// The file holds this login, with this refresh token. Tokens proxi refreshes replace it there.
    Shared(String),
}

pub(crate) fn find_holding<'a>(
    accounts: &'a [AccountRecord],
    provider: &str,
    credentials: &Credentials,
    link: Option<&crate::auth::native::Link>,
) -> Option<&'a AccountRecord> {
    fn same(a: Option<&str>, b: Option<&str>) -> bool {
        a.is_some_and(|a| !a.is_empty() && Some(a) == b)
    }
    fn differ(a: Option<&str>, b: Option<&str>) -> bool {
        matches!((a, b), (Some(a), Some(b)) if !a.eq_ignore_ascii_case(b))
    }
    fn refresh(credentials: &Credentials) -> Option<&str> {
        credentials.refresh_token.as_ref().map(Secret::expose)
    }
    accounts.iter().find(|account| {
        let saved = &account.credentials;
        link.is_some_and(|link| account.link.as_ref().is_some_and(|saved| saved.path == link.path))
            || same(refresh(saved), refresh(credentials))
            || same(Some(saved.access_token.expose()), Some(credentials.access_token.expose()))
            || account.provider == provider
                && same(saved.account_id.as_deref(), credentials.account_id.as_deref())
                && !differ(saved.email.as_deref(), credentials.email.as_deref())
    })
}

/// Reads and parses a credential file once so callers checking several providers avoid re-reading disk.
pub(crate) fn read_login_file(source: &Path) -> Result<(Value, Option<crate::auth::native::Link>)> {
    let raw = std::fs::read(source)?;
    if raw.len() > 1024 * 1024 {
        return Err(Error::InvalidRequest("credential file exceeds 1 MiB".into()));
    }
    let value: Value = serde_json::from_slice(&raw)?;
    let link = crate::auth::native::Link::detect(source, &value);
    Ok((value, link))
}

pub(crate) fn parse_login_value(
    provider: &dyn Provider,
    value: Value,
    link: Option<crate::auth::native::Link>,
) -> Result<(Credentials, Option<crate::auth::native::Link>)> {
    let mut credentials = provider.import_credentials(value)?;
    credentials.validate()?;
    if let Some(link) = &link {
        link.identify(&mut credentials);
    }
    Ok((credentials, link))
}

/// Reads a credential file as `provider`'s login. A native client's file comes with its link.
pub fn read_login(provider: &dyn Provider, source: &Path) -> Result<(Credentials, Option<crate::auth::native::Link>)> {
    let (value, link) = read_login_file(source)?;
    parse_login_value(provider, value, link)
}

pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 128
        || !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(Error::InvalidRequest(
            "account names must contain 1–128 letters, numbers, hyphens, or underscores".into(),
        ));
    }
    Ok(())
}

pub(crate) fn string(value: &Value, key: &str) -> Option<String> {
    value.get(key)?.as_str().map(str::trim).filter(|value| !value.is_empty()).map(String::from)
}

pub(crate) fn timestamp(value: &Value) -> Option<DateTime<Utc>> {
    if let Some(text) = value.as_str() {
        return DateTime::parse_from_rfc3339(text).ok().map(|date| date.with_timezone(&Utc));
    }
    let number = value.as_i64()?;
    if number > 10_000_000_000 { DateTime::from_timestamp_millis(number) } else { DateTime::from_timestamp(number, 0) }
}

/// Claims are hints for expiry and account identity. They never establish token validity.
pub(crate) fn claims(token: &str) -> Value {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    token
        .split('.')
        .nth(1)
        .and_then(|part| URL_SAFE_NO_PAD.decode(part.trim_end_matches('=')).ok())
        .and_then(|payload| serde_json::from_slice(&payload).ok())
        .unwrap_or(Value::Null)
}

/// Whole seconds from a JSON number or a numeric string. A fraction or a value beyond `i64` is rejected, as a
/// duration built from it would overflow. Reference: CLIProxyAPI 09b3a579, requestSIWCToken.
fn seconds(value: &Value) -> Option<i64> {
    let whole = |float: f64| {
        (float.is_finite() && float == float.trunc() && float.abs() < i64::MAX as f64).then_some(float as i64)
    };
    match value {
        Value::Number(number) => number.as_i64().or_else(|| whole(number.as_f64()?)),
        Value::String(text) => {
            let text = text.trim();
            text.parse().ok().or_else(|| whole(text.parse().ok()?))
        }
        _ => None,
    }
}

pub(crate) fn parse_tokens(value: &Value, previous: Option<&Credentials>) -> Result<Credentials> {
    let access = string(value, "access_token")
        .ok_or_else(|| Error::Authentication("token endpoint returned no access token".into()))?;
    let access_claims = claims(&access);
    let identity = string(value, "id_token").map(|token| claims(&token)).unwrap_or_else(|| access_claims.clone());
    let credentials = Credentials {
        access_token: Secret::new(access),
        refresh_token: string(value, "refresh_token")
            .map(Secret::new)
            .or_else(|| previous.and_then(|credentials| credentials.refresh_token.clone())),
        expires_at: seconds(&value["expires_in"])
            .filter(|seconds| *seconds > 0)
            .and_then(Duration::try_seconds)
            .and_then(|duration| Utc::now().checked_add_signed(duration))
            .or_else(|| timestamp(&access_claims["exp"]))
            .or_else(|| timestamp(&value["expired"]))
            .or_else(|| timestamp(&value["expires_at"])),
        account_id: string(value, "account_id")
            .or_else(|| string(&identity["https://api.openai.com/auth"], "chatgpt_account_id"))
            .or_else(|| string(&value["account"], "uuid"))
            .or_else(|| previous.and_then(|credentials| credentials.account_id.clone())),
        project_id: previous.and_then(|credentials| credentials.project_id.clone()),
        email: string(value, "email")
            .or_else(|| string(&identity, "email"))
            .or_else(|| string(&value["account"], "email_address"))
            .or_else(|| previous.and_then(|credentials| credentials.email.clone())),
        device_id: previous.and_then(|credentials| credentials.device_id.clone()),
        client_id: previous.and_then(|credentials| credentials.client_id.clone()),
        account_track: previous.and_then(|credentials| credentials.account_track.clone()),
        refreshed_at: Some(Utc::now()),
        issued: Some(Issued {
            id_token: string(value, "id_token").map(Secret::new),
            scopes: string(value, "scope").map(|scope| scope.split_whitespace().map(String::from).collect()),
            earliest_refresh_at: value.get("earliest_refresh_at").and_then(timestamp),
            refresh_expires_at: value["refresh_token_expires_in"]
                .as_i64()
                .filter(|seconds| *seconds > 0)
                .and_then(Duration::try_seconds)
                .and_then(|duration| Utc::now().checked_add_signed(duration)),
        }),
    };
    credentials.validate()?;
    Ok(credentials)
}
