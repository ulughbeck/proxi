//! Account changes shared by every interface. Successful changes also update the settings file.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::auth::oauth::OAuthConfig;
use crate::auth::{AccountRecord, Credentials, Store};
use crate::{Error, Provider, Result};

/// Account details suitable for display. Credential values and native file paths stay in the store.
#[derive(Debug, Clone, Serialize)]
pub struct AccountSummary {
    pub id: String,
    pub provider: String,
    pub email: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub shared_with: Option<String>,
}

impl From<AccountRecord> for AccountSummary {
    fn from(record: AccountRecord) -> Self {
        Self {
            id: record.id,
            provider: record.provider,
            email: record.credentials.email,
            expires_at: record.credentials.expires_at,
            shared_with: record.link.map(|link| link.client().to_string()),
        }
    }
}

/// A settings failure does not undo an account that was already saved or removed.
#[derive(Debug, Default, Serialize)]
pub struct ConfigUpdate {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AccountChange {
    pub account: AccountSummary,
    pub config: ConfigUpdate,
}

#[derive(Clone)]
pub struct Accounts {
    store: Store,
    config_path: PathBuf,
}

impl Accounts {
    pub fn new(store: Store, config_path: PathBuf) -> Self {
        Self { store, config_path }
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// These file operations are synchronous. Async callers should use a blocking worker.
    pub fn list(&self) -> Result<Vec<AccountSummary>> {
        Ok(self.store.list()?.into_iter().map(AccountSummary::from).collect())
    }

    /// The browser sign-in for an account of this name, or `None` when the provider has none. A saved name renews its
    /// account, so one that cannot be renewed fails here, before the user signs in.
    pub fn sign_in(&self, provider: &dyn Provider, name: Option<&str>) -> Result<Option<OAuthConfig>> {
        match name.filter(|name| self.store.contains(name)) {
            Some(name) => Ok(provider.oauth_again(&self.store.renewable(provider.id(), name)?.credentials)),
            None => Ok(provider.oauth()),
        }
    }

    /// Saves a new login. One signed in to again under its own name replaces the saved credentials.
    pub fn save(&self, provider: &dyn Provider, credentials: Credentials, name: Option<&str>) -> Result<AccountChange> {
        let saved = name.filter(|name| credentials.refresh_token.is_some() && self.store.contains(name));
        let account = if let Some(name) = saved {
            self.store.renew(provider.id(), name, credentials)?.into()
        } else {
            self.store.refuse_held(provider.id(), &credentials, None)?;
            self.store.insert(provider.id(), credentials, name)?.into()
        };
        Ok(AccountChange { account, config: self.sync() })
    }

    pub fn import(&self, provider: &dyn Provider, source: &Path, name: Option<&str>) -> Result<AccountChange> {
        let account = self.store.import(provider, source, name)?.into();
        Ok(AccountChange { account, config: self.sync() })
    }

    pub fn remove(&self, name: &str) -> Result<ConfigUpdate> {
        self.store.remove(name)?;
        Ok(self.sync())
    }

    pub fn sync(&self) -> ConfigUpdate {
        match self.store.names().and_then(|names| crate::config::Config::sync_accounts(&self.config_path, &names)) {
            Ok((added, removed)) => ConfigUpdate { added, removed, error: None },
            Err(error) => ConfigUpdate { error: Some(error.to_string()), ..Default::default() },
        }
    }
}

/// The providers that accept a credential file. Most files fit exactly one, so it need not be named. The error says
/// why none does, such as the login being saved already.
pub fn matching_providers<'a>(
    store: &Store,
    providers: impl IntoIterator<Item = &'a Arc<dyn Provider>>,
    path: &Path,
) -> Result<Vec<Arc<dyn Provider>>> {
    let Ok((value, link)) = crate::auth::read_login_file(path) else {
        return Err(Error::InvalidRequest("not a login or API key file proxi can read".into()));
    };
    let saved = store.list().ok();
    let mut fits = Vec::new();
    for provider in providers {
        let Ok((credentials, link)) = crate::auth::parse_login_value(provider.as_ref(), value.clone(), link.clone())
        else {
            continue;
        };
        if let Some(accounts) = &saved
            && let Some(account) = crate::auth::find_holding(accounts, provider.id(), &credentials, link.as_ref())
        {
            return Err(Error::InvalidRequest(format!("this login is already saved as {}", account.id)));
        }
        fits.push(provider.clone());
    }
    if fits.is_empty() {
        return Err(Error::InvalidRequest("not a login or API key file proxi can read".into()));
    }
    Ok(fits)
}
