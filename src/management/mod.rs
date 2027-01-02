//! Local dashboard HTTP adapters. Provider and routing decisions remain in the shared application modules.

mod accounts;
pub(crate) mod hub;
mod quota;
mod requests;
mod session;
mod settings;

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{
    ConnectInfo, DefaultBodyLimit, FromRequest, Query, State,
    rejection::{JsonRejection, QueryRejection},
};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::Gateway;
use crate::observability::{Database, Filter, GroupBy, LogFilter};

const DEVICE_CACHE_LIMIT: usize = 512;

/// How long a wrong dashboard password holds up the next sign-in, so guesses arrive at most once a second.
const FAILED_SIGN_IN_DELAY: Duration = Duration::from_secs(1);

pub(crate) struct Admin {
    token: String,
    started: Instant,
    pub(crate) config_lock: Mutex<()>,
    logins: accounts::LoginSessions,
    sessions: session::Sessions,
    device_names: Mutex<std::collections::HashMap<String, (Instant, Option<String>)>>,
    /// The address the server listens on. Outside loopback, the dashboard serves other machines too.
    listen: OnceLock<SocketAddr>,
    /// Taken by each sign-in, and held through the delay after a wrong password.
    sign_in: Arc<tokio::sync::Mutex<()>>,
}

impl Default for Admin {
    fn default() -> Self {
        Self {
            token: URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>()),
            started: Instant::now(),
            config_lock: Mutex::new(()),
            logins: accounts::LoginSessions::default(),
            sessions: session::Sessions::default(),
            device_names: Mutex::new(std::collections::HashMap::new()),
            listen: OnceLock::new(),
            sign_in: Arc::new(tokio::sync::Mutex::new(())),
        }
    }
}

impl Admin {
    pub(crate) fn listening(&self, address: SocketAddr) {
        let _ = self.listen.set(address);
    }

    fn network(&self) -> bool {
        self.listen.get().is_some_and(|address| !address.ip().to_canonical().is_loopback())
    }
}

#[derive(Debug)]
pub(super) struct ApiError(pub StatusCode, pub String);
pub(super) type ApiResult<T> = Result<T, ApiError>;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}

/// A JSON request body whose rejection is the same `{"error"}` response as every other management error.
pub(super) struct JsonBody<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for JsonBody<T> {
    type Rejection = ApiError;

    async fn from_request(request: Request<Body>, state: &S) -> Result<Self, ApiError> {
        match Json::<T>::from_request(request, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(JsonRejection::BytesRejection(_)) => {
                Err(ApiError(StatusCode::BAD_REQUEST, "Could not read the request body".into()))
            }
            Err(_) => Err(ApiError(StatusCode::BAD_REQUEST, "Invalid request body".into())),
        }
    }
}

impl From<crate::Error> for ApiError {
    fn from(error: crate::Error) -> Self {
        match error {
            crate::Error::InvalidRequest(message) | crate::Error::Authentication(message) => {
                Self(StatusCode::BAD_REQUEST, message)
            }
            crate::Error::Configuration(message) => Self(StatusCode::BAD_REQUEST, message),
            crate::Error::Storage(_) => Self(StatusCode::INTERNAL_SERVER_ERROR, "Could not access local data".into()),
            crate::Error::Json(_) => Self(StatusCode::BAD_REQUEST, "Invalid JSON data".into()),
            _ => Self(StatusCode::BAD_GATEWAY, "The provider request failed".into()),
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(_: anyhow::Error) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, "Could not read local data".into())
    }
}

impl From<tokio::task::JoinError> for ApiError {
    fn from(_: tokio::task::JoinError) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, "The management task stopped".into())
    }
}

pub(crate) fn router(gateway: &Arc<Gateway>) -> Router<Arc<Gateway>> {
    Router::new()
        .route("/admin/bootstrap", get(bootstrap))
        .route("/admin/session", post(login).delete(logout))
        .route("/admin/overview", get(overview))
        .route("/admin/doctor", post(doctor))
        .route("/admin/providers", get(accounts::providers))
        .route("/admin/accounts", post(accounts::add_key))
        .route("/admin/accounts/import", post(accounts::import_account))
        .route("/admin/accounts/{id}", delete(accounts::remove_account).patch(settings::save_account))
        .route("/admin/logins", post(accounts::start_login))
        .route("/admin/logins/{id}", get(accounts::login_status).delete(accounts::cancel_login))
        .route("/admin/logins/{id}/complete", post(accounts::complete_login))
        .route("/admin/config", get(settings::config).put(settings::save_config))
        .route("/admin/quota", get(settings::quota))
        .route("/admin/quota/refresh", post(settings::refresh_quota))
        .route("/admin/quota/history", get(quota::history))
        .route("/admin/logs", get(logs))
        .route("/admin/requests", get(requests::list))
        .route("/admin/requests/updates", post(requests::updates))
        .route("/admin/requests/{id}", get(requests::detail))
        .layer(DefaultBodyLimit::max(256 * 1024))
        .route_layer(middleware::from_fn_with_state(gateway.clone(), authorize))
}

/// The `Host` the request names, parsed under `scheme` without a path or credentials.
fn authority_with_scheme(headers: &HeaderMap, scheme: &str) -> Option<url::Url> {
    let authority = headers.get("host")?.to_str().ok()?;
    let url = url::Url::parse(&format!("{scheme}://{authority}")).ok()?;
    if url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    url.host()?;
    Some(url)
}

/// The `Host` the request names, as a URL without a path or credentials.
fn authority(headers: &HeaderMap) -> Option<url::Url> {
    authority_with_scheme(headers, "http")
}

fn is_local(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip).to_canonical().is_loopback(),
        None => false,
    }
}

/// A server on loopback serves the dashboard only to this machine, under its own name, and not through a proxy, so a
/// web page on a name rebound to 127.0.0.1 cannot reach it. A server listening outside loopback serves every machine
/// that reaches it, directly or through a reverse proxy, and the password session is what keeps it private.
async fn authorize(State(gateway): State<Arc<Gateway>>, request: Request<Body>, next: Next) -> Response {
    let is_bootstrap = request.uri().path() == "/admin/bootstrap" && request.method() == Method::GET;
    let mut password_configured = false;
    let allowed = (|| -> ApiResult<()> {
        let deny = || {
            ApiError(StatusCode::FORBIDDEN, "Open the dashboard on this computer using localhost or 127.0.0.1".into())
        };
        let origin = authority(request.headers()).ok_or_else(deny)?;
        if !gateway.admin.network() {
            let peer = request.extensions().get::<ConnectInfo<SocketAddr>>().ok_or_else(deny)?;
            if !peer.0.ip().to_canonical().is_loopback() || !is_local(&origin) {
                return Err(deny());
            }
            if ["forwarded", "x-forwarded-for", "x-forwarded-host", "tailscale-user-login"]
                .iter()
                .any(|header| request.headers().contains_key(*header))
            {
                return Err(deny());
            }
        }
        if let Some(site) = request.headers().get("sec-fetch-site")
            && !matches!(site.to_str().unwrap_or_default(), "same-origin" | "none")
        {
            return Err(ApiError(StatusCode::FORBIDDEN, "Cross-origin management requests are not allowed".into()));
        }
        // The scheme is not compared: a reverse proxy serves HTTPS while proxi sees plain HTTP. Parsing `Host` under
        // `Origin`'s scheme normalizes default ports so `Host: example.com:443` matches `Origin: https://example.com`.
        if let Some(provided) = request.headers().get("origin") {
            let provided = provided
                .to_str()
                .ok()
                .and_then(|value| url::Url::parse(value).ok())
                .filter(|url| matches!(url.scheme(), "http" | "https"));
            let matches = provided.is_some_and(|provided| {
                authority_with_scheme(request.headers(), provided.scheme()).is_some_and(|expected| {
                    provided.host_str() == expected.host_str() && provided.port() == expected.port()
                })
            });
            if !matches {
                return Err(ApiError(StatusCode::FORBIDDEN, "Cross-origin management requests are not allowed".into()));
            }
        }
        let path = request.uri().path();
        let is_login = path == "/admin/session" && request.method() == Method::POST;
        if !is_login {
            let configured_password = gateway.config().dashboard.password.clone();
            // The settings read an empty password as none.
            password_configured = configured_password.is_some();
            let password_digest =
                configured_password.as_ref().map(|password| session::password_digest(password.expose()));
            let cookie = session_cookie(request.headers());
            let valid = password_digest
                .is_some_and(|digest| gateway.admin.sessions.contains(cookie.as_deref().unwrap_or_default(), digest));
            if !valid {
                return Err(ApiError(StatusCode::UNAUTHORIZED, "Sign in to the dashboard".into()));
            }
            if is_bootstrap {
                return Ok(());
            }
            let provided =
                request.headers().get("x-proxi-admin").and_then(|value| value.to_str().ok()).unwrap_or_default();
            let expected = Sha256::digest(gateway.admin.token.as_bytes());
            let provided = Sha256::digest(provided.as_bytes());
            if expected.iter().zip(provided).fold(0u8, |difference, (left, right)| difference | (left ^ right)) != 0 {
                return Err(ApiError(StatusCode::FORBIDDEN, "Reload the page to reconnect to this gateway".into()));
            }
        }
        Ok(())
    })();
    let mut response = match allowed {
        Ok(()) => next.run(request).await,
        Err(error) if is_bootstrap && error.0 == StatusCode::UNAUTHORIZED => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"Sign in to the dashboard","password_configured":password_configured})),
        )
            .into_response(),
        Err(error) => error.into_response(),
    };
    response.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    response.headers_mut().insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    response
}

fn session_cookie(headers: &HeaderMap) -> Option<String> {
    headers.get("cookie")?.to_str().ok()?.split(';').find_map(|pair| {
        let (name, value) = pair.trim().split_once('=')?;
        (name == "proxi_session" && !value.is_empty()).then(|| value.to_owned())
    })
}

fn bootstrap_value(gateway: &Gateway) -> Value {
    json!({"token":gateway.admin.token})
}

async fn bootstrap(State(gateway): State<Arc<Gateway>>) -> Json<Value> {
    Json(bootstrap_value(&gateway))
}

#[derive(Deserialize)]
struct LoginInput {
    password: String,
}

async fn login(
    State(gateway): State<Arc<Gateway>>,
    headers: HeaderMap,
    input: Result<Json<LoginInput>, JsonRejection>,
) -> Response {
    let password = match input {
        Ok(Json(input)) => input.password,
        Err(_) => return ApiError(StatusCode::BAD_REQUEST, "Invalid sign-in request".into()).into_response(),
    };
    let configured = gateway.config().dashboard.password.clone();
    let Some(configured) = configured else {
        return ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "Set password under [dashboard] in config.toml to enable dashboard sign-in.".into(),
        )
        .into_response();
    };
    // Sign-ins take turns, and a wrong password keeps the turn through the delay, so concurrent guesses wait too. The
    // delay runs by itself: one that ended with its connection would let a guesser hang up and try again at once.
    let turn = gateway.admin.sign_in.clone().lock_owned().await;
    let configured_digest = session::password_digest(configured.expose());
    let provided_digest = session::password_digest(&password);
    if !session::constant_time_equal(&configured_digest, &provided_digest) {
        let delay = tokio::spawn(async move {
            tokio::time::sleep(FAILED_SIGN_IN_DELAY).await;
            drop(turn);
        });
        let _ = delay.await;
        return ApiError(StatusCode::UNAUTHORIZED, "Incorrect password.".into()).into_response();
    }
    let token = gateway.admin.sessions.create(configured_digest);
    // A page served over HTTPS, as through a reverse proxy, keeps the session off plain HTTP.
    let https = headers.get("origin").and_then(|value| value.to_str().ok()).is_some_and(|o| o.starts_with("https://"));
    let secure = if https { "; Secure" } else { "" };
    let cookie = format!("proxi_session={token}; HttpOnly; SameSite=Strict; Path=/admin; Max-Age=604800{secure}");
    let mut response = Json(bootstrap_value(&gateway)).into_response();
    response.headers_mut().insert("set-cookie", HeaderValue::from_str(&cookie).expect("session cookie is valid"));
    response
}

async fn logout(State(gateway): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    if let Some(token) = session_cookie(&headers) {
        gateway.admin.sessions.remove(&token);
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    response.headers_mut().insert(
        "set-cookie",
        HeaderValue::from_static("proxi_session=; HttpOnly; SameSite=Strict; Path=/admin; Max-Age=0"),
    );
    response
}

#[derive(Deserialize)]
struct OverviewQuery {
    #[serde(default = "default_since")]
    since: String,
}
fn default_since() -> String {
    "24h".into()
}

fn since(text: &str) -> ApiResult<i64> {
    crate::observability::since(text)
        .ok_or_else(|| ApiError(StatusCode::BAD_REQUEST, "Use a duration such as 1h, 24h, or 7d".into()))
}

async fn overview(
    State(gateway): State<Arc<Gateway>>,
    headers: HeaderMap,
    Query(query): Query<OverviewQuery>,
) -> ApiResult<Json<Value>> {
    let filter = Filter { since: since(&query.since)?, limit: 1000, ..Default::default() };
    let path = gateway.settings.logs.as_ref().map(|logs| logs.path().to_path_buf());
    let stats = tokio::task::spawn_blocking(move || -> ApiResult<Value> {
        let Some(path) = path else { return Ok(json!({"groups":[]})) };
        Ok(Database::open(&path)?.stats(&filter, GroupBy::Model)?)
    })
    .await??;
    let accounts = gateway.accounts();
    let config = gateway.config();
    let enabled = accounts.iter().filter(|account| !config.account(&account.id).disabled).count();
    let signed_out = accounts
        .iter()
        .filter(|account| !config.account(&account.id).disabled && account.needs_sign_in())
        .map(|account| account.identity().0.unwrap_or_else(|| account.id.clone()))
        .collect::<Vec<_>>();
    // Behind a reverse proxy the Host names the proxy, so the address the server listens on is shown when known.
    let listen = match gateway.admin.listen.get() {
        Some(listen) => listen.to_string(),
        None => headers.get("host").and_then(|value| value.to_str().ok()).unwrap_or_default().to_string(),
    };
    Ok(Json(
        json!({"uptime_seconds":gateway.admin.started.elapsed().as_secs(),"listen":listen,"account_count":accounts.len(),"enabled_count":enabled,"signed_out":signed_out,"stats":stats}),
    ))
}

async fn doctor(
    State(gateway): State<Arc<Gateway>>,
    headers: HeaderMap,
) -> ApiResult<Json<crate::diagnostics::CheckReport>> {
    // Behind a reverse proxy the Host names the proxy, so the address the server listens on decides when known.
    let address = match gateway.admin.listen.get() {
        Some(listen) => crate::diagnostics::local(*listen),
        None => {
            let url = authority(&headers)
                .filter(is_local)
                .ok_or_else(|| ApiError(StatusCode::BAD_REQUEST, "Invalid gateway address".into()))?;
            let ip = match url.host() {
                Some(url::Host::Ipv4(ip)) => ip.into(),
                Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip),
                _ => std::net::Ipv4Addr::LOCALHOST.into(),
            };
            SocketAddr::new(ip, url.port_or_known_default().unwrap_or(80))
        }
    };
    let config = gateway.config();
    let key = config.keys.values().next().map(|key| key.expose());
    Ok(Json(
        crate::diagnostics::check_all_with_clients(
            gateway.registry(),
            gateway.store(),
            &gateway.accounts(),
            address,
            key,
            gateway.clients.clone(),
        )
        .await?,
    ))
}

#[derive(Deserialize)]
struct LogsQuery {
    after: Option<String>,
    before: Option<String>,
    limit: Option<String>,
    level: Option<String>,
    search: Option<String>,
}

impl LogsQuery {
    fn filter(self) -> ApiResult<LogFilter> {
        let invalid = || ApiError(StatusCode::BAD_REQUEST, "Invalid log query".into());
        let after = self.after.map(|value| value.parse::<i64>().map_err(|_| invalid())).transpose()?;
        let before = self.before.map(|value| value.parse::<i64>().map_err(|_| invalid())).transpose()?;
        let limit = self.limit.map(|value| value.parse::<usize>().map_err(|_| invalid())).transpose()?.unwrap_or(200);
        if after.is_some_and(|value| value < 0)
            || before.is_some_and(|value| value <= 0)
            || (after.is_some() && before.is_some())
            || !(1..=1000).contains(&limit)
        {
            return Err(invalid());
        }
        let level = self.level.map(|level| level.to_ascii_uppercase());
        if level.as_deref().is_some_and(|level| !matches!(level, "TRACE" | "DEBUG" | "INFO" | "WARN" | "ERROR")) {
            return Err(invalid());
        }
        let search = self.search.map(|search| search.trim().to_owned()).filter(|search| !search.is_empty());
        if search.as_ref().is_some_and(|search| search.len() > 256) {
            return Err(invalid());
        }
        Ok(LogFilter { after, before, limit, level, search })
    }
}

async fn logs(
    State(gateway): State<Arc<Gateway>>,
    query: Result<Query<LogsQuery>, QueryRejection>,
) -> ApiResult<Json<Value>> {
    let Query(query) = query.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "Invalid log query".into()))?;
    let filter = query.filter()?;
    let path = gateway.settings.logs.as_ref().map(|logs| logs.path().to_path_buf());
    tokio::task::spawn_blocking(move || {
        let Some(path) = path else {
            return Ok(Json(json!({"available":false,"lines":[],"has_more":false,"has_older":false})));
        };
        let page = Database::open(&path)?.log_lines(&filter)?;
        Ok(Json(json!({"available":true,"has_more":page.has_more,"has_older":page.has_older,"lines":page.lines})))
    })
    .await?
}
