//! Provider implementations own authentication and upstream policy, not HTTP routing.

mod anthropic;
mod google;
mod openai;
mod openrouter;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::HeaderMap;
use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::auth::Credentials;
use crate::auth::oauth::OAuthConfig;
use crate::ir::{Format, Upstream};
use crate::{Error, Result};

pub use anthropic::{AnthropicApi, AnthropicOAuth, CLAUDE_CODE_VERSION};
pub use google::{ANTIGRAVITY_VERSION, GeminiApi, GeminiOAuth};
pub use openai::{CODEX_VERSION, OpenAiApi, OpenAiOAuth, OpenAiSiwc};
pub use openrouter::OpenRouter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Generate,
    WebSocket,
    Search,
    CountTokens,
    Compact,
}

pub struct Request<'a> {
    pub model: &'a str,
    pub headers: &'a HeaderMap,
    pub body: Value,
    pub stream: bool,
    pub operation: Operation,
    pub session_id: &'a str,
    /// Whether `session_id` names the client's session, rather than being made up for this request alone.
    pub client_session: bool,
    pub native: bool,
    /// The variants this account lists for the requested model. Empty for a concrete model.
    pub listed: &'a [String],
}

pub struct PreparedRequest {
    pub url: String,
    pub headers: HeaderMap,
    pub body: Value,
    /// Gives an upstream response, or one of its stream events, back the names the client knows, after the provider
    /// renamed something in the request, such as its tools. Returns whether it changed anything.
    pub restore: Option<Restore>,
}

pub type Restore = std::sync::Arc<dyn Fn(&mut Value) -> bool + Send + Sync>;

/// Which routing state a failed attempt cools down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Only the requested model on this account.
    Model,
    /// Every model on this account, such as a rejected token or an exhausted subscription quota.
    Account,
    /// Every model on this account until its login changes, such as a suspended account that no wait fixes.
    Credentials,
    /// Nothing. This account and model are not at fault, so another account takes this request and later requests
    /// still use them.
    Request,
}

/// An account refusal the client sees as it is: a status, a short machine-readable code, a message, and where to
/// appeal. Every text is free of credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denied {
    pub status: u16,
    /// Such as `tos_violation`.
    pub code: &'static str,
    /// The upstream's reason, such as `TOS_VIOLATION`, for clients that read Google's own error details.
    pub reason: &'static str,
    pub message: String,
    pub appeal_url: Option<String>,
}

/// A provider's reading of an upstream error response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// Status reported to the client and used to choose a default cooldown.
    pub status: u16,
    /// Another account may succeed, so this one cools down and the next candidate is tried.
    pub retryable: bool,
    pub scope: Scope,
    /// When the upstream said the limit resets.
    pub retry_after: Option<std::time::Duration>,
    /// Headers the provider built to describe a spent plan limit, answered to clients while the cooldown lasts.
    /// Only values the provider parsed and rebuilt belong here, never upstream headers as received.
    pub plan_limit: Vec<(String, String)>,
}

// Reference: CLIProxyAPI 6cbfa06e. Only the exact plain-text challenge describes the client.
pub(crate) fn signature_block(status: u16, bytes: &[u8]) -> bool {
    status == 403 && bytes.trim_ascii().eq_ignore_ascii_case(b"error code: 1010")
}

impl Failure {
    /// The model is not available to this account. Another account may have it.
    pub fn unsupported_model(status: u16) -> Self {
        Self {
            status,
            retryable: true,
            scope: Scope::Model,
            retry_after: Some(std::time::Duration::from_secs(3600)),
            plan_limit: Vec::new(),
        }
    }

    /// Status-based rules shared by every upstream.
    pub fn from_status(status: u16, headers: &HeaderMap) -> Self {
        Self {
            status,
            retryable: matches!(status, 401 | 402 | 403 | 408 | 429 | 500 | 502 | 503 | 504 | 529),
            // 402 is an account out of credit or with billing to settle, so no model on it will work.
            scope: if matches!(status, 401..=403) { Scope::Account } else { Scope::Model },
            retry_after: header(headers, "retry-after").and_then(retry_after),
            plan_limit: Vec::new(),
        }
    }

    /// The whole account is unusable for a while, such as a spent quota. Another account may succeed.
    pub fn account(status: u16, retry_after: Option<std::time::Duration>) -> Self {
        Self { status, retryable: true, scope: Scope::Account, retry_after, plan_limit: Vec::new() }
    }

    /// The attempt failed through no fault of the account, as when the model answered with nothing. Another account
    /// takes the request, and nothing cools down. Reference: CLIProxyAPI 7e82d0d1.
    pub fn once(status: u16) -> Self {
        Self { status, retryable: true, scope: Scope::Request, retry_after: None, plan_limit: Vec::new() }
    }

    /// The account is suspended, so every model on it stays out of rotation until its login changes. No wait fixes
    /// it, so there is no retry time.
    pub fn suspended(status: u16) -> Self {
        Self { status, retryable: true, scope: Scope::Credentials, retry_after: None, plan_limit: Vec::new() }
    }

    /// The request itself is refused, and every other account would refuse it too, so nothing cools down.
    pub fn request(status: u16) -> Self {
        Self { status, retryable: false, scope: Scope::Model, retry_after: None, plan_limit: Vec::new() }
    }
}

/// How an account is paid for. Everything that differs between the two follows from this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// An OAuth sign-in to a flat-rate plan. Its model list adds to the provider's naming rules, since a plan can
    /// serve models its list leaves out, unless the provider [lists every model](Provider::lists_every_model).
    Subscription,
    /// An API key the user enters, billed per token, so it is only used after subscriptions. It serves exactly the
    /// models its upstream lists.
    ApiKey,
}

impl Kind {
    /// Routing tier. Lower tiers are tried first.
    pub fn priority(self) -> u8 {
        match self {
            Self::Subscription => 0,
            Self::ApiKey => 1,
        }
    }
}

/// Add a provider by implementing this trait and registering it. The gateway has no provider switch.
pub trait Provider: Send + Sync {
    fn id(&self) -> &'static str;
    /// Vendor quota format retained by read-only management endpoints.
    fn quota_source(&self) -> Option<crate::usage::QuotaSource> {
        None
    }
    /// Name shown in sign-in menus.
    fn label(&self) -> &'static str {
        self.id()
    }
    /// The client version this provider presents as, for a provider that presents as one. A model list read under
    /// another version is read again, since the upstream lists models by client version.
    fn client_version(&self) -> Option<String> {
        None
    }
    fn kind(&self) -> Kind {
        Kind::Subscription
    }
    /// Whether an account's model list names every model it serves, so routing sends it nothing else. A plan's list
    /// can leave out models it still serves, so only API keys' lists are complete unless the provider knows better.
    fn lists_every_model(&self) -> bool {
        self.kind() == Kind::ApiKey
    }
    fn http_profile(&self) -> crate::transport::Profile {
        crate::transport::Profile::Standard
    }
    /// The wire format the upstream takes.
    fn format(&self) -> Upstream;
    fn accepts_model(&self, model: &str) -> bool;
    fn supports_websocket(&self) -> bool {
        false
    }
    /// Whether the provider can serve this operation at all. Routing passes over accounts that cannot, so the
    /// request reaches one that can instead of failing on the first account it tried.
    fn handles(&self, _operation: Operation) -> bool {
        true
    }
    fn requires_stream(&self, _operation: Operation, _model: &str) -> bool {
        false
    }
    /// Whether the upstream compacts a conversation itself when a Responses request's input carries a
    /// `compaction_trigger` item. Otherwise the gateway asks it for a separate compaction.
    fn compacts_inline(&self) -> bool {
        false
    }
    fn upstream_operation(&self, operation: Operation) -> Operation {
        operation
    }
    /// Returns a replacement only when the request needs rewriting before translation.
    fn input(&self, _source: Format, _operation: Operation, _body: &Value) -> Result<Option<Value>> {
        Ok(None)
    }
    fn output(&self, _operation: Operation, value: Value, _model: &str, _body: &Value) -> Result<Value> {
        Ok(value)
    }
    fn local_response(&self, _operation: Operation, _body: &Value, _model: &str) -> Result<Option<Value>> {
        Ok(None)
    }
    fn prepare(&self, request: Request<'_>, credentials: &Credentials) -> Result<PreparedRequest>;
    /// Fits a prepared body to the account's image generation setting. `sent` is the body [`Self::prepare`] was
    /// given. Only an upstream with a hosted image tool has anything to change.
    fn fit_images(&self, _body: &mut Value, _sent: &Value, _setting: crate::config::ImageGeneration) {}
    /// Last change to the serialized body before it is sent, such as a signature over its exact bytes.
    fn finalize(&self, _operation: Operation, body: Vec<u8>) -> Result<Vec<u8>> {
        Ok(body)
    }
    /// The finalized body compressed for the wire, with its `Content-Encoding`, or `None` to send it as it is. The
    /// request log keeps the uncompressed body.
    fn compress(&self, _config: &crate::config::Config, _body: &[u8]) -> Option<(&'static str, Vec<u8>)> {
        None
    }
    /// Whether an error answer to a compressed request refuses its encoding. The gateway then sends the request once
    /// more, uncompressed, on the same account. Non-JSON errors arrive as strings.
    fn refused_encoding(&self, _status: u16, _error: &Value) -> bool {
        false
    }
    /// The request again without what the upstream refused in it, such as encrypted reasoning made on another
    /// account or a setting the model rejects. The gateway retries it once on the same account.
    fn repair(&self, _status: u16, _error: &Value, _body: &Value) -> Option<Value> {
        None
    }
    /// Classify a non-success response. `body` is the parsed error body, or null when it is not JSON.
    fn classify(&self, status: u16, headers: &HeaderMap, _body: &Value) -> Failure {
        Failure::from_status(status, headers)
    }
    /// How long to wait before the same account is asked the same again, after `tried` such tries, when the answer is
    /// one that usually passes in a moment.
    fn asks_again(
        &self,
        _status: u16,
        _headers: &HeaderMap,
        _body: &Value,
        _tried: u32,
    ) -> Option<std::time::Duration> {
        None
    }
    /// A refusal of the account that the client should read as it is, such as a terms-of-service suspension with
    /// its appeal link, when no other account is left to take the request.
    fn denied(&self, _status: u16, _body: &Value) -> Option<Denied> {
        None
    }
    /// Models this account can use, read from the upstream, as entries described in `crate::models`. `None` means
    /// the upstream has no list.
    fn list_models<'a>(
        &'a self,
        _client: &'a wreq::Client,
        _credentials: &'a Credentials,
    ) -> BoxFuture<'a, Result<Option<Vec<Value>>>> {
        Box::pin(async { Ok(None) })
    }
    /// Confirms the account works with a request that generates nothing, and describes it in lines for
    /// `proxi doctor`.
    fn check<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
    ) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            match self.list_models(client, credentials).await? {
                Some(models) => Ok(vec![format!("{} models available", models.len())]),
                None => Ok(vec!["credentials load; this provider has no account check".into()]),
            }
        })
    }
    /// Usage the upstream reported on a response's headers.
    fn usage_from_headers(&self, _headers: &HeaderMap) -> Option<crate::usage::Usage> {
        None
    }
    /// Usage reported in a WebSocket event.
    fn usage_from_event(&self, _event: &Value) -> Option<crate::usage::Usage> {
        None
    }
    /// Usage and banked resets from the upstream's usage endpoint. `None` when the provider has none. `known` is a
    /// recent reading whose reset list may be kept instead of listed again; `None` asks for a fresh list.
    fn read_usage<'a>(
        &'a self,
        _client: &'a wreq::Client,
        _credentials: &'a Credentials,
        _known: Option<&'a crate::usage::Usage>,
    ) -> BoxFuture<'a, Result<Option<crate::usage::Usage>>> {
        Box::pin(async { Ok(None) })
    }
    /// Spends a banked reset. It cannot be undone. `request` names the spend: asking again under it is the same spend.
    /// An error means that nothing was sent.
    fn redeem_reset<'a>(
        &'a self,
        _client: &'a wreq::Client,
        _credentials: &'a Credentials,
        _id: &'a str,
        _request: &'a str,
    ) -> BoxFuture<'a, Result<Spent>> {
        Box::pin(async { Err(Error::InvalidRequest("this provider cannot spend banked resets".into())) })
    }
    fn import_credentials(&self, value: Value) -> Result<Credentials>;
    fn oauth(&self) -> Option<OAuthConfig> {
        None
    }
    /// The sign-in that renews a saved account. It differs only where the grant belongs to a client issued to proxi.
    fn oauth_again(&self, _saved: &Credentials) -> Option<OAuthConfig> {
        self.oauth()
    }
    fn device(&self) -> Option<crate::auth::oauth::DeviceConfig> {
        None
    }
    /// How long before expiry `up` refreshes the token in the background. `None` refreshes only on demand.
    fn refresh_lead(&self) -> Option<std::time::Duration> {
        None
    }
    /// Providers can also request an update when imported credentials lack account identity.
    fn needs_credential_update(&self, credentials: &Credentials) -> bool {
        credentials.needs_refresh()
    }
    fn refresh<'a>(
        &'a self,
        _client: &'a wreq::Client,
        _credentials: &'a Credentials,
        _force: bool,
    ) -> BoxFuture<'a, Result<Credentials>> {
        Box::pin(async { Err(Error::Authentication("this provider does not support token refresh".into())) })
    }
    fn exchange<'a>(
        &'a self,
        _client: &'a wreq::Client,
        _authorization: &'a crate::auth::oauth::Authorization,
        _verifier: &'a str,
        _state: &'a str,
    ) -> BoxFuture<'a, Result<Credentials>> {
        Box::pin(async { Err(Error::Authentication("this provider does not support OAuth login".into())) })
    }
}

#[derive(Default, Clone)]
pub struct Registry {
    providers: BTreeMap<String, Arc<dyn Provider>>,
}

impl Registry {
    pub fn builtins() -> Self {
        let mut registry = Self::default();
        registry.register(Arc::new(OpenAiOAuth::default())).expect("unique built-in provider");
        registry.register(Arc::new(AnthropicOAuth::default())).expect("unique built-in provider");
        registry.register(Arc::new(OpenAiSiwc::default())).expect("unique built-in provider");
        registry.register(Arc::new(OpenAiApi::default())).expect("unique built-in provider");
        registry.register(Arc::new(AnthropicApi::default())).expect("unique built-in provider");
        registry.register(Arc::new(GeminiApi::default())).expect("unique built-in provider");
        registry.register(Arc::new(GeminiOAuth::default())).expect("unique built-in provider");
        registry.register(Arc::new(OpenRouter::default())).expect("unique built-in provider");
        registry
    }

    pub fn register(&mut self, provider: Arc<dyn Provider>) -> Result<()> {
        if self.providers.contains_key(provider.id()) {
            return Err(Error::Configuration(format!("duplicate provider: {}", provider.id())));
        }
        self.providers.insert(provider.id().into(), provider);
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn Provider>> {
        self.providers.get(id).cloned()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn Provider>> {
        self.providers.values()
    }
}

/// The first line `proxi doctor` shows for a subscription: `signed in as <email> (<plan> plan)`, or what is known of
/// it.
pub(crate) fn signed_in(email: Option<&str>, plan: Option<&str>) -> Option<String> {
    match (email, plan) {
        (Some(email), Some(plan)) => Some(format!("signed in as {email} ({plan} plan)")),
        (Some(email), None) => Some(format!("signed in as {email}")),
        (None, Some(plan)) => Some(format!("{plan} plan")),
        (None, None) => None,
    }
}

pub(crate) fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().map(str::trim).filter(|value| !value.is_empty())
}

pub(crate) fn insert(headers: &mut HeaderMap, name: &'static str, value: &str) -> Result<()> {
    let mut value = axum::http::HeaderValue::from_str(value)
        .map_err(|_| Error::InvalidRequest(format!("invalid {name} header")))?;
    if matches!(name, "authorization" | "x-api-key" | "x-goog-api-key") {
        value.set_sensitive(true);
    }
    headers.insert(name, value);
    Ok(())
}

/// Reads an API key from a credential file: `{"api_key": ...}` or a client's own key field.
pub(crate) fn import_api_key(value: &Value, fields: &[&str]) -> Result<Credentials> {
    let key = ["api_key", "key"]
        .iter()
        .chain(fields)
        .find_map(|field| crate::auth::string(value, field))
        .ok_or_else(|| Error::Authentication("credential file contains no API key".into()))?;
    Credentials::api_key(&key)
}

/// The upstream's own error text. Most upstreams use `error.message`; some ChatGPT errors use `detail`.
pub(crate) fn error_message(body: &Value) -> Option<&str> {
    body["error"]["message"]
        .as_str()
        .or_else(|| body[0]["error"]["message"].as_str())
        .or_else(|| body["error"].as_str())
        .or_else(|| body["detail"].as_str())
        .or_else(|| body["message"].as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// What the upstream said about a banked reset it was asked to spend.
pub enum Spent {
    Confirmed,
    /// The upstream said that it spent nothing.
    Refused(Error),
    /// It may have been spent: the answer was lost or settles nothing.
    Unknown(Error),
}

/// Sends a request that spends a banked reset, once. Only the answers in `refusals`, and the statuses for a rejected
/// login and a rate limit, prove that nothing was spent. Reference: CLIProxyAPI Management Center
/// claimClaudeResetGrant.
pub(crate) async fn spend(
    request: wreq::RequestBuilder,
    field: &str,
    done: [&str; 2],
    refusals: &[&str],
    complaint: &str,
) -> Result<Spent> {
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) if error.is_connect() => return Err(Error::Transport(error)),
        Err(error) => return Ok(Spent::Unknown(Error::Transport(error))),
    };
    let value = match json(response).await {
        Ok(value) => value,
        Err(error) if matches!(error.status(), 401 | 403 | 429) => return Ok(Spent::Refused(error)),
        Err(error) => return Ok(Spent::Unknown(error)),
    };
    let said = value[field].as_str().unwrap_or("no answer");
    if done.contains(&said) {
        return Ok(Spent::Confirmed);
    }
    let error = Error::Upstream { status: 502, message: format!("{complaint}: {said}"), retry_after: None };
    Ok(if refusals.contains(&said) { Spent::Refused(error) } else { Spent::Unknown(error) })
}

/// Reads a JSON response, or the upstream's error for it.
pub(crate) async fn json(response: wreq::Response) -> Result<Value> {
    let status = response.status().as_u16();
    let retry_after = header(response.headers(), "retry-after").and_then(retry_after);
    let body = crate::auth::oauth::read_body(response, 8 * 1024 * 1024).await?;
    let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        let message = error_message(&value).map_or_else(|| format!("upstream returned HTTP {status}"), String::from);
        return Err(Error::Upstream { status, message, retry_after });
    }
    Ok(value)
}

/// Reads a model-list response, or the upstream's error for it.
pub(crate) async fn model_list(response: wreq::Response) -> Result<Value> {
    let value = json(response).await?;
    if !value["data"].is_array() {
        return Err(Error::Upstream { status: 502, message: "model list has no data array".into(), retry_after: None });
    }
    Ok(value)
}

/// A point in time from a rate-limit header: Unix seconds or milliseconds, possibly fractional, RFC 3339, or an
/// HTTP date. Reference: CLIProxyAPI parseUnixOrTimestamp.
pub(crate) fn reset_time(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let text = text.trim();
    if let Ok(number) = text.parse::<f64>() {
        let seconds = if number > 1e11 { number / 1000.0 } else { number };
        return (seconds.is_finite() && seconds > 0.0)
            .then(|| chrono::DateTime::from_timestamp_millis((seconds * 1000.0) as i64))
            .flatten();
    }
    chrono::DateTime::parse_from_rfc3339(text)
        .or_else(|_| chrono::DateTime::parse_from_rfc2822(text))
        .ok()
        .map(|time| time.with_timezone(&chrono::Utc))
}

/// A `Retry-After` value: seconds, possibly fractional, or an HTTP date.
pub(crate) fn retry_after(text: &str) -> Option<std::time::Duration> {
    let text = text.trim();
    if let Ok(seconds) = text.parse::<f64>() {
        return std::time::Duration::try_from_secs_f64(seconds).ok();
    }
    let time = chrono::DateTime::parse_from_rfc2822(text).ok()?.with_timezone(&chrono::Utc);
    (time - chrono::Utc::now()).to_std().ok()
}
