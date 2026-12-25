use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::task::AbortHandle;

use crate::accounts::{AccountChange, AccountSummary, Accounts, ConfigUpdate, matching_providers};
use crate::auth::oauth::{self, BrowserLogin, Login};
use crate::auth::{Credentials, native};
use crate::gateway::Gateway;
use crate::management::{ApiError, ApiResult, JsonBody};
use crate::providers::{Kind, Provider};

const SESSION_LIMIT: usize = 16;
const SESSION_LIFETIME: Duration = Duration::from_secs(15 * 60);

#[derive(Default)]
pub(super) struct LoginSessions {
    sessions: std::sync::Mutex<HashMap<String, Arc<Session>>>,
}

impl Drop for LoginSessions {
    fn drop(&mut self) {
        let sessions = self.sessions.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner);
        for session in sessions.values() {
            if let Some(task) = session.task.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
                task.abort();
            }
        }
    }
}

struct Session {
    id: String,
    provider: String,
    name: Option<String>,
    method: &'static str,
    created: Instant,
    login: tokio::sync::Mutex<Option<Login>>,
    status: std::sync::Mutex<LoginStatus>,
    task: std::sync::Mutex<Option<AbortHandle>>,
}

#[derive(Clone)]
enum LoginStatus {
    Pending,
    Saving,
    Complete(AccountSummary, Option<String>),
    Failed(String),
    Cancelled,
}

#[derive(Serialize)]
struct ProviderRow {
    id: &'static str,
    label: &'static str,
    kind: &'static str,
    oauth: bool,
    device: bool,
}

pub(super) async fn providers(State(gateway): State<Arc<Gateway>>) -> ApiResult<Json<Value>> {
    let registry = gateway.registry().clone();
    let store = gateway.store().clone();
    let config = gateway.config();
    let (providers, accounts) = tokio::task::spawn_blocking(move || {
        let accounts = store
            .list()?
            .into_iter()
            .map(|record| {
                let id = record.id.clone();
                let summary = AccountSummary::from(record);
                let disabled = config.accounts.get(&id).is_some_and(|settings| settings.disabled);
                let mut value = serde_json::to_value(&summary).unwrap_or_default();
                value["disabled"] = json!(disabled);
                value
            })
            .collect::<Vec<_>>();
        let providers = registry
            .iter()
            .map(|provider| ProviderRow {
                id: provider.id(),
                label: provider.label(),
                kind: if provider.kind() == Kind::ApiKey { "api-key" } else { "subscription" },
                oauth: provider.oauth().is_some(),
                device: provider.device().is_some(),
            })
            .collect::<Vec<_>>();
        Ok::<_, crate::Error>((providers, accounts))
    })
    .await??;
    Ok(Json(json!({"providers": providers, "accounts": accounts})))
}

#[derive(Deserialize)]
pub(super) struct AddKey {
    provider: String,
    name: Option<String>,
    key: String,
}

pub(super) async fn add_key(
    State(gateway): State<Arc<Gateway>>,
    JsonBody(input): JsonBody<AddKey>,
) -> ApiResult<Json<Value>> {
    let provider = gateway.registry().get(&input.provider).ok_or_else(|| bad("Unknown provider"))?;
    if provider.kind() != Kind::ApiKey {
        return Err(bad("This provider does not accept API keys"));
    }
    let credentials =
        provider.import_credentials(json!({"api_key": input.key.trim()})).map_err(|_| bad("Invalid API key"))?;
    let result = persist_account(&gateway, provider, credentials, input.name).await?;
    Ok(Json(change_json(result)))
}

#[derive(Deserialize)]
pub(super) struct ImportAccount {
    provider: Option<String>,
    name: Option<String>,
    path: Option<String>,
    source: Option<String>,
}

pub(super) async fn import_account(
    State(gateway): State<Arc<Gateway>>,
    JsonBody(input): JsonBody<ImportAccount>,
) -> ApiResult<Json<Value>> {
    let source = input.source.as_deref();
    let path = match (input.path.as_deref(), source) {
        (Some(path), None) => native::expand(path),
        (None, Some("codex")) => native_path(native::Format::Codex)?,
        (None, Some("claude")) => native_path(native::Format::ClaudeCode)?,
        (Some(_), Some(_)) => return Err(bad("Set either path or source")),
        (None, None) => return Err(bad("Set path or source")),
        (None, Some(_)) => return Err(bad("Unknown import source")),
    };
    let store = gateway.store().clone();
    let registry = gateway.registry().clone();
    let config_path = config_path(&gateway)?;
    let name = input.name;
    let provider_id = input.provider;
    let target = gateway.clone();
    let change = tokio::task::spawn_blocking(move || {
        let _lock = target.admin.config_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let candidates = if let Some(id) = provider_id {
            vec![registry.get(&id).ok_or_else(|| crate::Error::InvalidRequest("unknown provider".into()))?]
        } else {
            matching_providers(&store, registry.iter(), &path)?
        };
        if candidates.len() != 1 {
            return Err(crate::Error::InvalidRequest("Choose a provider for this credential file".into()));
        }
        Accounts::new(store, config_path).import(candidates[0].as_ref(), &path, name.as_deref())
    })
    .await??;
    let change = reload_after_save(&gateway, change).await?;
    Ok(Json(change_json(change)))
}

pub(super) async fn remove_account(
    State(gateway): State<Arc<Gateway>>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    let store = gateway.store().clone();
    let config_path = config_path(&gateway)?;
    let target = gateway.clone();
    let update = tokio::task::spawn_blocking(move || {
        let _lock =
            target.admin.config_lock.lock().map_err(|_| crate::Error::Configuration("config lock failed".into()))?;
        if !store.names()?.iter().any(|name| name == &id) {
            return Err(ApiError(StatusCode::NOT_FOUND, "Account not found".into()));
        }
        Ok(Accounts::new(store, config_path).remove(&id)?)
    })
    .await??;
    let update = if gateway.reload().await.is_err() {
        ConfigUpdate { error: Some("Gateway reload failed; restart proxi.".into()), ..update }
    } else {
        update
    };
    Ok(Json(json!({"config": update})))
}

#[derive(Deserialize)]
pub(super) struct StartLogin {
    provider: String,
    name: Option<String>,
    method: String,
}

pub(super) async fn start_login(
    State(gateway): State<Arc<Gateway>>,
    JsonBody(input): JsonBody<StartLogin>,
) -> ApiResult<Json<Value>> {
    let provider = gateway.registry().get(&input.provider).ok_or_else(|| bad("Unknown provider"))?;
    if provider.oauth().is_none() && provider.device().is_none() {
        return Err(bad("Use the API key form for this provider"));
    }
    let method = input.method.as_str();
    let id = uuid::Uuid::new_v4().to_string();
    if !matches!(method, "manual" | "browser" | "device") {
        return Err(bad("Method must be browser, manual, or device"));
    }
    if let Some(name) = input.name.as_deref() {
        crate::auth::validate_name(name)
            .map_err(|_| bad("Account names must use 1–128 letters, numbers, hyphens, or underscores"))?;
    }
    let accounts = Accounts::new(gateway.store().clone(), config_path(&gateway)?);
    let (target, name) = (provider.clone(), input.name.clone());
    let oauth = tokio::task::spawn_blocking(move || accounts.sign_in(target.as_ref(), name.as_deref()))
        .await
        .map_err(|_| unavailable())?
        .map_err(|error| bad(&error.to_string()))?;
    let session = Arc::new(Session {
        id: id.clone(),
        provider: input.provider.clone(),
        name: input.name.clone(),
        method: if method == "manual" {
            "manual"
        } else if method == "browser" {
            "browser"
        } else {
            "device"
        },
        created: Instant::now(),
        login: tokio::sync::Mutex::new(None),
        status: std::sync::Mutex::new(LoginStatus::Pending),
        task: std::sync::Mutex::new(None),
    });
    let (url, user_code) = match method {
        "manual" => {
            let oauth = oauth.ok_or_else(|| bad("This provider has no browser sign-in"))?;
            let login = Login::new(&oauth).map_err(|_| bad("Could not start sign-in"))?;
            let url = login.url.clone();
            insert_session(&gateway, session.clone())?;
            *session.login.lock().await = Some(login);
            (Some(url), None)
        }
        "browser" => {
            let oauth = oauth.ok_or_else(|| bad("This provider has no browser sign-in"))?;
            let browser = BrowserLogin::start(&oauth).await.map_err(|_| bad("Could not start browser sign-in"))?;
            insert_session(&gateway, session.clone())?;
            let url = browser.url().to_string();
            let client = gateway.clients.get(provider.http_profile()).clone();
            spawn_credentials_task(&gateway, session.clone(), provider.clone(), session.name.clone(), async move {
                browser.finish(provider.as_ref(), &client).await
            });
            (Some(url), None)
        }
        "device" => {
            let oauth = oauth.ok_or_else(|| bad("This provider has no device sign-in"))?;
            let device = provider.device().ok_or_else(|| bad("This provider has no device sign-in"))?;
            let client = gateway.clients.get(provider.http_profile()).clone();
            let challenge = oauth::start_device(&client, &oauth, &device)
                .await
                .map_err(|_| bad("Could not start device sign-in"))?;
            insert_session(&gateway, session.clone())?;
            let url = challenge.verification_url.clone();
            let code = challenge.user_code.clone();
            spawn_credentials_task(&gateway, session.clone(), provider.clone(), session.name.clone(), async move {
                oauth::finish_device(&client, &oauth, &device, challenge).await
            });
            (Some(url), Some(code))
        }
        _ => unreachable!(),
    };
    Ok(Json(json!({"id": id, "status":"pending", "method":session.method, "url":url, "user_code":user_code})))
}

pub(super) async fn login_status(
    State(gateway): State<Arc<Gateway>>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    let session = find_session(&gateway, &id)?;
    Ok(Json(status_json(&session)))
}

#[derive(Deserialize)]
pub(super) struct CompleteLogin {
    redirect: String,
}

pub(super) async fn complete_login(
    State(gateway): State<Arc<Gateway>>,
    AxumPath(id): AxumPath<String>,
    JsonBody(input): JsonBody<CompleteLogin>,
) -> ApiResult<Json<Value>> {
    let session = find_session(&gateway, &id)?;
    if session.method != "manual" {
        return Err(bad("Only manual sign-in accepts a redirect"));
    }
    let provider = gateway.registry().get(&session.provider).ok_or_else(unavailable)?;
    let client = gateway.clients.get(provider.http_profile()).clone();
    let mut login_slot = session.login.lock().await;
    let status = session.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !matches!(*status, LoginStatus::Pending) {
        return Err(conflict("Sign-in is no longer pending"));
    }
    let login = login_slot.as_ref().ok_or_else(|| conflict("Sign-in was already submitted"))?;
    let authorization =
        login.authorization_from_redirect(&input.redirect).map_err(|_| bad("Redirect is invalid or has expired"))?;
    let login = login_slot.take().expect("manual login present");
    let weak = Arc::downgrade(&gateway);
    let session_copy = session.clone();
    let handle = tokio::spawn(async move {
        let creds = provider.exchange(&client, &authorization, &login.verifier, &login.state).await;
        finish_credentials(weak, session_copy.clone(), provider, session_copy.name.clone(), creds).await;
    });
    *session.task.lock().map_err(|_| unavailable())? = Some(handle.abort_handle());
    drop(handle);
    drop(status);
    drop(login_slot);
    Ok(Json(json!({"id":id, "status":"pending"})))
}

pub(super) async fn cancel_login(
    State(gateway): State<Arc<Gateway>>,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Json<Value>> {
    let session = find_session(&gateway, &id)?;
    let status = {
        let mut status = session.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*status, LoginStatus::Saving) {
            return Err(conflict("The account is being saved"));
        }
        if matches!(*status, LoginStatus::Pending) {
            *status = LoginStatus::Cancelled;
            if let Some(task) = session.task.lock().map_err(|_| unavailable())?.take() {
                task.abort();
            }
        }
        status_name(&status)
    };
    session.login.lock().await.take();
    Ok(Json(json!({"id":id, "status":status})))
}

fn insert_session(gateway: &Gateway, session: Arc<Session>) -> ApiResult<()> {
    let mut sessions = gateway.admin.logins.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    prune_sessions(&mut sessions);
    if sessions.len() >= SESSION_LIMIT {
        let terminal = sessions
            .iter()
            .filter(|(_, current)| {
                !matches!(
                    *current.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
                    LoginStatus::Pending | LoginStatus::Saving
                )
            })
            .min_by_key(|(_, current)| current.created)
            .map(|(id, _)| id.clone());
        if let Some(id) = terminal {
            sessions.remove(&id);
        }
    }
    let active = sessions
        .values()
        .filter(|current| {
            matches!(
                *current.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
                LoginStatus::Pending | LoginStatus::Saving
            )
        })
        .count();
    if active >= SESSION_LIMIT || sessions.len() >= SESSION_LIMIT {
        return Err(ApiError(StatusCode::CONFLICT, "Too many sign-ins are active".into()));
    }
    sessions.insert(session.id.clone(), session);
    Ok(())
}

fn find_session(gateway: &Gateway, id: &str) -> ApiResult<Arc<Session>> {
    let mut sessions = gateway.admin.logins.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    prune_sessions(&mut sessions);
    sessions.get(id).cloned().ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "Sign-in session not found".into()))
}

fn status_json(session: &Session) -> Value {
    let status = session.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    match status {
        LoginStatus::Pending => json!({"id":session.id,"status":"pending","cancellable":true}),
        LoginStatus::Saving => json!({"id":session.id,"status":"pending","cancellable":false}),
        LoginStatus::Complete(account, warning) => {
            json!({"id":session.id,"status":"complete","account":account,"error":warning})
        }
        LoginStatus::Failed(error) => json!({"id":session.id,"status":"failed","error":error}),
        LoginStatus::Cancelled => json!({"id":session.id,"status":"cancelled"}),
    }
}

fn status_name(status: &LoginStatus) -> &'static str {
    match status {
        LoginStatus::Pending | LoginStatus::Saving => "pending",
        LoginStatus::Complete(_, _) => "complete",
        LoginStatus::Failed(_) => "failed",
        LoginStatus::Cancelled => "cancelled",
    }
}

fn spawn_credentials_task<F>(
    gateway: &Arc<Gateway>,
    session: Arc<Session>,
    provider: Arc<dyn Provider>,
    name: Option<String>,
    future: F,
) where
    F: std::future::Future<Output = crate::Result<Credentials>> + Send + 'static,
{
    // Cancellation must see the task handle before it changes the pending state.
    let status = session.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !matches!(*status, LoginStatus::Pending) {
        return;
    }
    let weak = Arc::downgrade(gateway);
    let task_session = session.clone();
    let handle = tokio::spawn(async move {
        finish_credentials(weak, task_session, provider, name, future.await).await;
    });
    *session.task.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle.abort_handle());
    drop(status);
    drop(handle);
}

async fn finish_credentials(
    weak: Weak<Gateway>,
    session: Arc<Session>,
    provider: Arc<dyn Provider>,
    name: Option<String>,
    result: crate::Result<Credentials>,
) {
    let Ok(credentials) = result else {
        let mut status = session.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*status, LoginStatus::Pending) {
            *status = LoginStatus::Failed("Sign-in failed. Start a new sign-in and try again.".into());
        }
        return;
    };
    {
        let mut status = session.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !matches!(*status, LoginStatus::Pending) {
            return;
        }
        *status = LoginStatus::Saving;
    }
    let Some(gateway) = weak.upgrade() else {
        return;
    };
    let store = gateway.store().clone();
    let path = match gateway.settings.config_path.clone() {
        Some(path) => path,
        None => {
            *session.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                LoginStatus::Failed("Account settings are unavailable.".into());
            return;
        }
    };
    let target = gateway.clone();
    let saved = tokio::task::spawn_blocking(move || {
        let _lock = target.admin.config_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Accounts::new(store, path).save(provider.as_ref(), credentials, name.as_deref())
    })
    .await;
    match saved {
        Ok(Ok(change)) => {
            let warning = if gateway.reload().await.is_err() {
                Some("Gateway reload failed; restart proxi.".into())
            } else {
                change.config.error.clone()
            };
            *session.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                LoginStatus::Complete(change.account, warning);
        }
        _ => {
            *session.status.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                LoginStatus::Failed("Could not save the signed-in account.".into())
        }
    }
}

async fn persist_account(
    gateway: &Arc<Gateway>,
    provider: Arc<dyn Provider>,
    credentials: Credentials,
    name: Option<String>,
) -> ApiResult<AccountChange> {
    let store = gateway.store().clone();
    let path = config_path(gateway)?;
    let target = gateway.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _lock = target.admin.config_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Accounts::new(store, path).save(provider.as_ref(), credentials, name.as_deref())
    })
    .await??;
    reload_after_save(gateway, result).await
}

async fn reload_after_save(gateway: &Arc<Gateway>, change: AccountChange) -> ApiResult<AccountChange> {
    if gateway.reload().await.is_err() {
        return Ok(AccountChange {
            account: change.account,
            config: ConfigUpdate { error: Some("Gateway reload failed; restart proxi.".into()), ..change.config },
        });
    }
    Ok(change)
}

fn change_json(change: AccountChange) -> Value {
    json!({"account":change.account,"config":change.config})
}
fn config_path(gateway: &Gateway) -> ApiResult<PathBuf> {
    gateway.settings.config_path.clone().ok_or_else(unavailable)
}
fn native_path(format: native::Format) -> ApiResult<PathBuf> {
    format.default_path().ok_or_else(|| bad("Home directory is unavailable"))
}
fn bad(message: &str) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, message.into())
}
fn conflict(message: &str) -> ApiError {
    ApiError(StatusCode::CONFLICT, message.into())
}
fn unavailable() -> ApiError {
    ApiError(StatusCode::SERVICE_UNAVAILABLE, "Account settings are unavailable".into())
}
fn prune_sessions(sessions: &mut HashMap<String, Arc<Session>>) {
    sessions.retain(|_, session| {
        if session.created.elapsed() < SESSION_LIFETIME {
            return true;
        }
        if let Some(task) = session.task.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
            task.abort();
        }
        false
    });
}
