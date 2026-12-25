//! Shared PKCE and token exchange. Providers supply their own OAuth policy.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, oneshot};
use url::Url;

use crate::auth::Credentials;
use crate::providers::Provider;
use crate::{Error, Result};

#[derive(Clone, Copy)]
pub enum Encoding {
    Form,
    Json,
}

#[derive(Clone)]
pub struct OAuthConfig {
    pub authorize_url: &'static str,
    pub token_url: String,
    /// A provider with dynamic registration replaces this with the client the sign-in was issued.
    pub client_id: String,
    pub redirect_uri: &'static str,
    pub redirect_parameter: &'static str,
    pub scope: &'static str,
    pub refresh_scope: Option<&'static str>,
    /// The API the tokens are for (RFC 8707), sent with the authorization and every token request.
    pub resource: Option<&'static str>,
    pub encoding: Encoding,
    pub token_state: bool,
    pub extra_authorize: Vec<(String, String)>,
}

pub struct Login {
    pub url: String,
    client_id: String,
    pub state: String,
    pub verifier: String,
}

impl Login {
    pub fn new(config: &OAuthConfig) -> Result<Self> {
        let verifier = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 64]>());
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let state = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let mut url = Url::parse(config.authorize_url)
            .map_err(|_| Error::Configuration("invalid authorization endpoint".into()))?;
        {
            let mut query = url.query_pairs_mut();
            if !config.client_id.is_empty() {
                query.append_pair("client_id", &config.client_id).append_pair("response_type", "code");
            }
            if !config.scope.is_empty() {
                query.append_pair("scope", config.scope);
            }
            query
                .extend_pairs([
                    (config.redirect_parameter, config.redirect_uri),
                    ("code_challenge", challenge.as_str()),
                    ("code_challenge_method", "S256"),
                    ("state", state.as_str()),
                ])
                .extend_pairs(config.resource.map(|resource| ("resource", resource)))
                .extend_pairs(config.extra_authorize.iter().map(|(name, value)| (name.as_str(), value.as_str())));
        }
        Ok(Self { url: url.into(), client_id: config.client_id.clone(), state, verifier })
    }

    pub fn authorization_from_redirect(&self, text: &str) -> Result<Authorization> {
        let code = self.code_from_redirect(text)?;
        let client_id = Url::parse(text.trim()).ok().and_then(|url| {
            url.query_pairs().find(|(name, _)| name == "client_id").map(|(_, value)| value.into_owned())
        });
        Ok(self.authorization(code, client_id))
    }

    /// A callback may leave the client out when the sign-in already named the one it was issued.
    fn authorization(&self, code: String, client_id: Option<String>) -> Authorization {
        let client_id = client_id.or_else(|| Some(self.client_id.clone()).filter(|id| !id.is_empty()));
        Authorization { code, client_id }
    }

    pub fn code_from_redirect(&self, text: &str) -> Result<String> {
        if let Ok(url) = Url::parse(text.trim()) {
            let query: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
            if query.get("state") != Some(&self.state) {
                return Err(Error::Authentication("OAuth state mismatch".into()));
            }
            if query.contains_key("error") {
                return Err(Error::Authentication("authorization was rejected".into()));
            }
            return query
                .get("code")
                .filter(|code| !code.is_empty())
                .cloned()
                .ok_or_else(|| Error::Authentication("redirect contains no authorization code".into()));
        }
        // Claude's hosted callback displays code#state instead of a redirect URL.
        match text.trim().split_once('#') {
            Some((code, state)) if !code.is_empty() && state == self.state => Ok(code.into()),
            _ => Err(Error::Authentication("paste the full redirect URL or code#state".into())),
        }
    }
}

/// Token endpoint errors that mean the refresh token can never work again. Google reports a Workspace session that
/// must be reauthenticated as `invalid_rapt`, or as `invalid_grant` with that subtype. Reference: CLIProxyAPI
/// ParseTerminalOAuthGrantError, commit bdf40d52. Deviation: its `invalid_client` and `unauthorized_client` are left
/// out, since they condemn proxi's client registration rather than the account, and signing in again cannot help.
const DEAD_GRANTS: &[&str] = &[
    "invalid_grant",
    "invalid_rapt",
    "token_revoked",
    "invalid_refresh_token",
    "refresh_token_reused",
    "refresh_token_expired",
    "refresh_token_revoked",
    "refresh_token_invalidated",
    "token_expired",
];

/// The end of the error for a refresh token that can never work again. [`is_dead_grant`] looks for it.
pub const SIGN_IN_AGAIN: &str = "this account must sign in again";

/// The end of the error for a Claude account that Anthropic has put on hold. Its refresh token is dead too, but new
/// credentials cannot renew it until Anthropic lifts the hold. Reference: CLIProxyAPI e171b9ec.
pub const ON_HOLD: &str = "Anthropic has put this account on hold, so signing in again cannot help";

/// The end of the error for a refresh that may have rotated the token without a usable answer. [`is_unknown_outcome`]
/// looks for it.
pub const OUTCOME_UNKNOWN: &str = "this account may need to sign in again";

/// Whether the token endpoint rejected the refresh token for good, so only new credentials can renew the account.
pub fn is_dead_grant(error: &Error) -> bool {
    matches!(error, Error::Authentication(message) if message.ends_with(SIGN_IN_AGAIN) || message.ends_with(ON_HOLD))
}

/// Whether the token endpoint refused the refresh because the account is on hold.
pub fn is_on_hold(error: &Error) -> bool {
    matches!(error, Error::Authentication(message) if message.ends_with(ON_HOLD))
}

/// Whether a refresh request may have reached the token endpoint and rotated the refresh token, but no usable answer
/// came back. Sending the same token again could revoke the login it shares with a client.
pub fn is_unknown_outcome(error: &Error) -> bool {
    matches!(error, Error::Authentication(message) if message.ends_with(OUTCOME_UNKNOWN))
}

/// Whether the refresh token must not be sent again, for either reason.
pub fn is_spent(error: &Error) -> bool {
    is_dead_grant(error) || is_unknown_outcome(error)
}

/// How [`request_token`] words a refusal that carries an OAuth error code, which follows in parentheses.
const REFUSED: &str = "token endpoint rejected the request (";

/// The OAuth error code of a token request the endpoint refused, such as `invalid_scope`.
pub(crate) fn refusal_code(error: &Error) -> Option<&str> {
    let Error::Authentication(message) = error else { return None };
    message.strip_prefix(REFUSED)?.split_once(')').map(|(code, _)| code)
}

/// The error for a refresh that was skipped after an unknown outcome.
pub fn unknown_outcome() -> Error {
    Error::Authentication(format!("an earlier refresh may have spent the refresh token; {OUTCOME_UNKNOWN}"))
}

/// The error for a refresh that was skipped because the same token was already rejected.
pub fn dead_grant() -> Error {
    Error::Authentication(format!("the refresh token was rejected before; {SIGN_IN_AGAIN}"))
}

/// A rate limit or server error is `Error::Upstream`, which a refresh may retry. Any other rejection is
/// `Error::Authentication`.
pub(crate) async fn request_token(
    client: &wreq::Client,
    config: &OAuthConfig,
    params: &BTreeMap<&str, String>,
) -> Result<Value> {
    let request = client.post(&config.token_url).header("accept", "application/json");
    let request = match config.encoding {
        Encoding::Form => request.form(params),
        Encoding::Json => request.json(params),
    };
    let response = request.timeout(Duration::from_secs(30)).send().await.map_err(Error::Transport)?;
    let status = response.status().as_u16();
    if (200..300).contains(&status) {
        // The endpoint answered, so a body that does not parse is an upstream failure, not a bad request.
        return serde_json::from_slice(&read_body(response, 1024 * 1024).await?).map_err(|_| Error::Upstream {
            status: 502,
            message: "token endpoint returned an unreadable body".into(),
            retry_after: None,
        });
    }
    let retry_after =
        crate::providers::header(response.headers(), "retry-after").and_then(crate::providers::retry_after);
    if status == 429 || status >= 500 {
        return Err(Error::Upstream { status, message: format!("token endpoint returned HTTP {status}"), retry_after });
    }
    let body: Value = read_body(response, 64 * 1024)
        .await
        .ok()
        .and_then(|body| serde_json::from_slice(&body).ok())
        .unwrap_or_default();
    let code =
        body["error"].as_str().or_else(|| body["error"]["code"].as_str()).or_else(|| body["error"]["type"].as_str());
    let mut message = match code {
        Some(code) => format!("{REFUSED}{code})"),
        None => format!("token endpoint returned HTTP {status}"),
    };
    if code.is_some_and(|code| DEAD_GRANTS.contains(&code)) {
        // Claude reports a held account as `invalid_grant` with this description or a restricted-page URI. The URI
        // carries a reference code, so it stays out of the message.
        let on_hold = body["error_description"] == "account_on_hold"
            || body["error_uri"].as_str().is_some_and(|uri| uri.starts_with("https://claude.ai/restricted"));
        message.push_str(&format!("; {}", if on_hold { ON_HOLD } else { SIGN_IN_AGAIN }));
    }
    Err(Error::Authentication(message))
}

pub async fn exchange_token(
    client: &wreq::Client,
    config: &OAuthConfig,
    code: &str,
    verifier: &str,
    state: &str,
) -> Result<Value> {
    let mut params = BTreeMap::from([
        ("grant_type", "authorization_code".into()),
        ("client_id", config.client_id.clone()),
        ("code", code.into()),
        ("code_verifier", verifier.into()),
        ("redirect_uri", config.redirect_uri.into()),
    ]);
    if config.token_state {
        params.insert("state", state.into());
    }
    if let Some(resource) = config.resource {
        params.insert("resource", resource.into());
    }
    request_token(client, config, &params).await
}

/// Retries a rate limit or failed connection twice. Any other failure after the request was sent, such as a server
/// error, a dropped connection, or a body that does not parse, may have rotated the refresh token, and sending the
/// spent one again can revoke the login it shares with Codex or Claude Code. Those fail with an error that
/// [`is_unknown_outcome`] recognizes, and the caller latches the token. CLIProxyAPI's RefreshTokensWithRetry also
/// retries server errors. Reference: CLIProxyAPI 68cd7572, which keeps the failure stage for the same reason.
///
/// The refresh opens its own connection with the provider's `profile`. A pooled connection the server has quietly
/// closed would fail as a dropped connection, which latches the token although nothing was sent, while a new one
/// fails to connect, which is safe to retry. Reference: CLIProxyAPI 2d992d12, which isolates refreshes from stale
/// pooled connections.
pub async fn refresh_token(
    profile: crate::transport::Profile,
    config: &OAuthConfig,
    credentials: &Credentials,
) -> Result<Value> {
    let refresh =
        credentials.refresh_token.as_ref().filter(|token| !token.expose().is_empty()).ok_or_else(|| {
            Error::Authentication("no refresh token; import fresh credentials or log in again".into())
        })?;
    let client = crate::transport::unpooled(profile)
        .map_err(|error| Error::Configuration(format!("cannot build the token refresh client: {error}")))?;
    let client = &client;
    let mut params = BTreeMap::from([
        ("grant_type", "refresh_token".into()),
        ("client_id", config.client_id.clone()),
        ("refresh_token", refresh.expose().into()),
    ]);
    if let Some(resource) = config.resource {
        params.insert("resource", resource.into());
    }
    // A client's own grant may hold more scopes than proxi asks for at sign-in. Asking for exactly those keeps
    // the refreshed token as capable as the one it replaces.
    if let Some(scope) = config.refresh_scope {
        let granted = credentials.issued.as_ref().and_then(|issued| issued.scopes.as_ref()).filter(|s| !s.is_empty());
        params.insert("scope", granted.map_or_else(|| scope.to_string(), |scopes| scopes.join(" ")));
    }
    for attempt in 1.. {
        let error = match request_token(client, config, &params).await {
            Err(error @ Error::Upstream { status: 429, .. }) => error,
            Err(Error::Transport(error)) if error.is_connect() => Error::Transport(error),
            Err(error @ (Error::Transport(_) | Error::Upstream { status: 500.., .. })) => {
                return Err(Error::Authentication(format!(
                    "the token endpoint may have rotated the refresh token ({error}); {OUTCOME_UNKNOWN}"
                )));
            }
            result => return result,
        };
        let wait = error.retry_after().unwrap_or(Duration::from_secs(attempt));
        if attempt == 3 || wait > Duration::from_secs(10) {
            return Err(error);
        }
        tracing::warn!("token refresh attempt {attempt} failed: {error}; retrying");
        tokio::time::sleep(wait).await;
    }
    unreachable!("the retry loop returns")
}

pub(crate) async fn read_body(response: wreq::Response, limit: usize) -> Result<Vec<u8>> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(Error::Transport)?;
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(Error::Upstream {
                status: 502,
                message: "upstream response exceeds the configured limit".into(),
                retry_after: None,
            });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub struct Authorization {
    pub code: String,
    /// The client the code was issued to, which a dynamic registration names in its callback.
    pub client_id: Option<String>,
}

type CallbackResult = std::result::Result<Authorization, &'static str>;

struct CallbackState {
    state: String,
    sender: Mutex<Option<oneshot::Sender<CallbackResult>>>,
}

#[derive(Deserialize)]
struct Callback {
    client_id: Option<String>,
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

async fn callback(
    State(state): State<Arc<CallbackState>>,
    Query(query): Query<Callback>,
) -> (StatusCode, &'static str) {
    // OpenRouter omits state on denial. This can reject a login, but never authorize one.
    // Reference: OpenRouter OAuth PKCE, state parameter.
    let denied_without_state = query.error.is_some() && query.state.is_none();
    if query.state.as_deref() != Some(state.state.as_str()) && !denied_without_state {
        return (StatusCode::BAD_REQUEST, "OAuth state mismatch. Return to the terminal.");
    }
    let result = if query.error.is_some() {
        Err("authorization was rejected")
    } else {
        query
            .code
            .filter(|code| !code.is_empty())
            .map(|code| Authorization { code, client_id: query.client_id })
            .ok_or("authorization code is missing")
    };
    let success = result.is_ok();
    if let Some(sender) = state.sender.lock().await.take() {
        let _ = sender.send(result);
    }
    if success {
        (StatusCode::OK, "Sign-in complete. Return to the terminal.")
    } else {
        (StatusCode::BAD_REQUEST, "Sign-in failed. Return to the terminal.")
    }
}

/// A browser authorization in progress. The callback listener is owned by this value.
pub struct BrowserLogin {
    login: Login,
    receiver: Option<oneshot::Receiver<CallbackResult>>,
    shutdown: Option<oneshot::Sender<()>>,
    server: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
}

impl BrowserLogin {
    /// Bind before returning the URL, so a fast browser cannot race the listener.
    pub async fn start(config: &OAuthConfig) -> Result<Self> {
        let login = Login::new(config)?;
        let redirect =
            Url::parse(config.redirect_uri).map_err(|_| Error::Configuration("invalid callback URL".into()))?;
        let port = redirect.port().ok_or_else(|| Error::Configuration("callback port is missing".into()))?;
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await.map_err(|error| {
            Error::Configuration(format!(
                "cannot listen for the sign-in callback on port {port} ({error}); close the program using it, \
                 or choose the paste sign-in method"
            ))
        })?;
        let (sender, receiver) = oneshot::channel();
        let state = Arc::new(CallbackState { state: login.state.clone(), sender: Mutex::new(Some(sender)) });
        let router = Router::new().route(redirect.path(), get(callback)).with_state(state);
        let (shutdown, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
        });
        Ok(Self { login, receiver: Some(receiver), shutdown: Some(shutdown), server: Some(server) })
    }

    pub fn url(&self) -> &str {
        &self.login.url
    }

    pub async fn finish(mut self, provider: &dyn Provider, client: &wreq::Client) -> Result<Credentials> {
        let receiver = self.receiver.take().expect("browser login can finish only once");
        let authorization = match tokio::time::timeout(Duration::from_secs(300), receiver).await {
            Err(_) => Err(Error::Authentication("sign-in timed out".into())),
            Ok(Err(_)) => Err(Error::Authentication("callback listener stopped".into())),
            Ok(Ok(Err(message))) => Err(Error::Authentication(message.into())),
            Ok(Ok(Ok(authorization))) => Ok(authorization),
        };
        self.stop().await;
        let Authorization { code, client_id } = authorization?;
        let authorization = self.login.authorization(code, client_id);
        provider.exchange(client, &authorization, &self.login.verifier, &self.login.state).await
    }

    pub async fn cancel(mut self) {
        self.stop().await;
    }

    async fn stop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(server) = self.server.as_mut() {
            if tokio::time::timeout(Duration::from_secs(2), &mut *server).await.is_err() {
                server.abort();
                let _ = server.await;
            }
            self.server.take();
        }
    }
}

impl Drop for BrowserLogin {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(server) = self.server.take() {
            server.abort();
        }
    }
}

/// Device login is separate from browser PKCE: the authorization server supplies the verifier.
#[derive(Clone)]
pub struct DeviceConfig {
    pub user_code_url: String,
    pub poll_url: String,
    pub verification_url: String,
    pub redirect_uri: &'static str,
}

pub struct DeviceChallenge {
    pub verification_url: String,
    pub user_code: String,
    device_auth_id: String,
    interval: Duration,
}

impl std::fmt::Debug for DeviceChallenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceChallenge").field("verification_url", &self.verification_url).finish_non_exhaustive()
    }
}

pub async fn start_device(
    client: &wreq::Client,
    oauth: &OAuthConfig,
    config: &DeviceConfig,
) -> Result<DeviceChallenge> {
    let response = client
        .post(&config.user_code_url)
        .json(&serde_json::json!({"client_id":oauth.client_id}))
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(Error::Transport)?;
    if !response.status().is_success() {
        return Err(Error::Authentication(format!("device login returned HTTP {}", response.status().as_u16())));
    }
    let value: Value = serde_json::from_slice(&read_body(response, 1024 * 1024).await?)?;
    let user_code = crate::auth::string(&value, "user_code")
        .or_else(|| crate::auth::string(&value, "usercode"))
        .ok_or_else(|| Error::Authentication("device login returned no user code".into()))?;
    let device_auth_id = crate::auth::string(&value, "device_auth_id")
        .ok_or_else(|| Error::Authentication("device login returned no authorization ID".into()))?;
    let interval = value["interval"]
        .as_u64()
        .or_else(|| value["interval"].as_str()?.trim().parse().ok())
        .filter(|v| *v > 0)
        .unwrap_or(5)
        .min(60);
    Ok(DeviceChallenge {
        verification_url: config.verification_url.clone(),
        user_code,
        device_auth_id,
        interval: Duration::from_secs(interval),
    })
}

pub async fn finish_device(
    client: &wreq::Client,
    oauth: &OAuthConfig,
    config: &DeviceConfig,
    challenge: DeviceChallenge,
) -> Result<Credentials> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(900);
    loop {
        let response = tokio::time::timeout_at(
            deadline,
            client
                .post(&config.poll_url)
                .json(&serde_json::json!({"device_auth_id":challenge.device_auth_id,"user_code":challenge.user_code}))
                .timeout(Duration::from_secs(30))
                .send(),
        )
        .await
        .map_err(|_| Error::Authentication("device login timed out".into()))?
        .map_err(Error::Transport)?;
        let status = response.status();
        if status.is_success() {
            let value: Value = serde_json::from_slice(&read_body(response, 1024 * 1024).await?)?;
            let code = crate::auth::string(&value, "authorization_code")
                .ok_or_else(|| Error::Authentication("device login returned no authorization code".into()))?;
            let verifier = crate::auth::string(&value, "code_verifier")
                .ok_or_else(|| Error::Authentication("device login returned no PKCE verifier".into()))?;
            if crate::auth::string(&value, "code_challenge").as_deref()
                != Some(URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())).as_str())
            {
                return Err(Error::Authentication("device login PKCE challenge mismatch".into()));
            }
            let mut oauth = oauth.clone();
            oauth.redirect_uri = config.redirect_uri;
            let tokens = exchange_token(client, &oauth, &code, &verifier, "").await?;
            return crate::auth::parse_tokens(&tokens, None);
        }
        if !matches!(status.as_u16(), 403 | 404) {
            return Err(Error::Authentication(format!("device login polling returned HTTP {}", status.as_u16())));
        }
        drop(response);
        if tokio::time::timeout_at(deadline, tokio::time::sleep(challenge.interval)).await.is_err() {
            return Err(Error::Authentication("device login timed out".into()));
        }
    }
}
