//! Google Gemini through the public API or the Antigravity Code Assist subscription.

use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::{Failure, Kind, Operation, PreparedRequest, Provider, Request, Scope, insert};
use crate::auth::oauth::{self, Encoding, OAuthConfig};
use crate::auth::{Credentials, Secret, parse_tokens, string, timestamp};
use crate::ir::{Format, Upstream};
use crate::thinking::Level;
use crate::{Error, Result};

mod schema;
mod transient;

const CLIENT_ID: &str = "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
// Reference: CLIProxyAPI internal/auth/antigravity/constants.go. This is an embedded installed-client credential.
const CLIENT_SECRET: &str = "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";
// Reference: CLIProxyAPI 8a6dcb9b. New logins use Unified OAuth. A refresh must use the client that issued the grant.
const UNIFIED_ID: &str = "884354919052-36trc1jjb3tguiac32ov6cod268c5blh.apps.googleusercontent.com";
const UNIFIED_SECRET: &str = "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";
const TRACK: &str = "x-aicode-account-track";

const BUSINESS: &str = "business";
/// The scopes a Unified refresh names. `aicode` is last, since a business account goes without it.
const UNIFIED_SCOPES: [&str; 6] = [
    "https://www.googleapis.com/auth/cloud-platform",
    "https://www.googleapis.com/auth/userinfo.email",
    "https://www.googleapis.com/auth/userinfo.profile",
    "https://www.googleapis.com/auth/cclog",
    "https://www.googleapis.com/auth/experimentsandconfigs",
    "https://www.googleapis.com/auth/aicode",
];
/// OAuth errors by which an organization's policy refuses a scope. Reference: CLIProxyAPI 2ce2c934c,
/// IsUnifiedOAuthScopeRefusal.
const SCOPE_REFUSALS: [&str; 8] = [
    "org_internal",
    "access_denied",
    "invalid_scope",
    "policy_enforced",
    "restricted_client",
    "access_not_configured",
    "admin_policy_enforced",
    "insufficient_scope_authorize",
];

fn unified(credentials: &Credentials) -> bool {
    credentials.client_id.as_deref() == Some(UNIFIED_ID)
}

/// The account track a Unified grant's requests name. Reference: CLIProxyAPI 2ce2c934c, AccountTrackForMetadata.
fn track(credentials: &Credentials) -> Option<&'static str> {
    unified(credentials).then_some(match credentials.account_track.as_deref() {
        Some(BUSINESS) => BUSINESS,
        _ => "consumer",
    })
}

fn tracked(request: wreq::RequestBuilder, credentials: &Credentials) -> wreq::RequestBuilder {
    match track(credentials) {
        Some(track) => request.header(TRACK, track),
        None => request,
    }
}

fn imported_unified(value: &Value) -> bool {
    match string(value, "oauth_client").unwrap_or_default().trim().to_ascii_lowercase().as_str() {
        "unified" | "enterprise" | "gcp" => true,
        "legacy" | "consumer" => false,
        _ => value["unified"] == true || string(value, "client_id").as_deref() == Some(UNIFIED_ID),
    }
}

// The Antigravity release proxi presents as, and that release's changelist. Each release has its own changelist, so
// they change together. Reference: CLIProxyAPI antigravityFallbackVersion and its changelist map, commit 1db26aa9.
macro_rules! release {
    () => {
        "2.43.1"
    };
}
macro_rules! changelist {
    () => {
        "1051944599"
    };
}
pub const ANTIGRAVITY_VERSION: &str = release!();
const USER_AGENT: &str =
    concat!("antigravity/hub/", release!(), " (aidev_client; os_type=darwin; arch=arm64; cl=", changelist!(), ")");

pub struct GeminiApi {
    base_url: String,
}

impl Default for GeminiApi {
    fn default() -> Self {
        Self::with_endpoint("https://generativelanguage.googleapis.com/v1beta")
    }
}

impl GeminiApi {
    pub fn with_endpoint(base_url: impl Into<String>) -> Self {
        Self { base_url: base_url.into().trim_end_matches('/').into() }
    }
}

impl Provider for GeminiApi {
    fn id(&self) -> &'static str {
        "gemini-api"
    }
    fn label(&self) -> &'static str {
        "Google Gemini"
    }
    fn kind(&self) -> Kind {
        Kind::ApiKey
    }
    fn format(&self) -> Upstream {
        Upstream::Gemini
    }
    fn accepts_model(&self, model: &str) -> bool {
        gemini_model(model)
    }
    fn handles(&self, operation: Operation) -> bool {
        matches!(operation, Operation::Generate | Operation::CountTokens | Operation::Compact)
    }
    /// A Responses compaction asks for a summary, which `output` seals into a capsule. Reference: CLIProxyAPI 760ed40e.
    fn upstream_operation(&self, operation: Operation) -> Operation {
        if operation == Operation::Compact { Operation::Generate } else { operation }
    }
    fn input(&self, source: Format, operation: Operation, body: &Value) -> Result<Option<Value>> {
        let compact = source == Format::Responses && operation == Operation::Compact;
        compact.then(|| crate::compaction::summary(body.clone())).transpose()
    }

    fn prepare(&self, request: Request<'_>, credentials: &Credentials) -> Result<PreparedRequest> {
        let model = model_path(request.model)?;
        let action = match request.operation {
            Operation::Generate if request.stream => "streamGenerateContent?alt=sse",
            Operation::Generate => "generateContent",
            Operation::CountTokens => "countTokens",
            _ => return Err(Error::InvalidRequest("Gemini does not support this operation".into())),
        };
        // Reference: CLIProxyAPI GeminiExecutor.Execute and CountTokens, commit 9717e325.
        let mut headers = HeaderMap::new();
        let mut key = HeaderValue::from_str(credentials.access_token.expose())
            .map_err(|_| Error::Authentication("invalid Gemini API key".into()))?;
        key.set_sensitive(true);
        headers.insert("x-goog-api-key", key);
        insert(&mut headers, "content-type", "application/json")?;
        insert(&mut headers, "accept", if request.stream { "text/event-stream" } else { "application/json" })?;
        let mut inner = request.body;
        if request.native {
            group_native_function_responses(&mut inner);
        }
        content_boundaries(&mut inner, request.operation == Operation::Generate);
        // A request for more output than the model can write is refused, so it asks for the model's limit instead.
        // Reference: CLIProxyAPI capGeminiMaxOutputTokensDoc, c1040cc0, and ba4ca1c2.
        if let Some(limit) = crate::models::get(model).and_then(|entry| entry["max_completion_tokens"].as_u64()) {
            for config_key in ["generationConfig", "generation_config"] {
                if let Some(config) = inner.get_mut(config_key).and_then(Value::as_object_mut) {
                    for token_key in ["maxOutputTokens", "max_output_tokens"] {
                        if config.get(token_key).and_then(Value::as_u64).is_some_and(|tokens| tokens > limit) {
                            config.insert(token_key.into(), limit.into());
                        }
                    }
                }
            }
        }
        let body = if request.operation == Operation::CountTokens {
            // The public API counts system instructions and tools only through generateContentRequest.
            // Reference: Google Generative Language API models.countTokens request contract.
            let mut generate = inner;
            generate["model"] = format!("models/{model}").into();
            json!({"generateContentRequest":generate})
        } else {
            inner
        };
        Ok(PreparedRequest { url: format!("{}/models/{model}:{action}", self.base_url), headers, body, restore: None })
    }

    fn classify(&self, status: u16, headers: &HeaderMap, body: &Value) -> Failure {
        classify(status, headers, body, false)
    }
    fn denied(&self, _status: u16, body: &Value) -> Option<super::Denied> {
        denied(body)
    }
    fn repair(&self, status: u16, error: &Value, body: &Value) -> Option<Value> {
        without_signatures(status, error, body)
    }

    fn output(&self, operation: Operation, value: Value, model: &str, _body: &Value) -> Result<Value> {
        match operation {
            Operation::CountTokens => count_tokens_output(value),
            Operation::Compact => crate::compaction::finish(value, model),
            _ => Ok(value),
        }
    }

    fn list_models<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
    ) -> BoxFuture<'a, Result<Option<Vec<Value>>>> {
        Box::pin(async move {
            // Reference: Google Generative Language API models.list and CLIProxyAPI GeminiExecutor API-key transport.
            let mut models = Vec::new();
            let mut next = None::<String>;
            for _ in 0..100 {
                let mut url = url::Url::parse(&format!("{}/models", self.base_url))
                    .map_err(|_| Error::Configuration("invalid Gemini endpoint".into()))?;
                if let Some(token) = next.as_deref() {
                    url.query_pairs_mut().append_pair("pageToken", token);
                }
                let response = client
                    .get(url.as_str())
                    .header("x-goog-api-key", credentials.access_token.expose())
                    .timeout(Duration::from_secs(20))
                    .send()
                    .await
                    .map_err(Error::Transport)?;
                let value = super::json(response).await?;
                let entries = value["models"].as_array().ok_or_else(|| Error::Upstream {
                    status: 502,
                    message: "Gemini model list has no models array".into(),
                    retry_after: None,
                })?;
                for entry in entries {
                    let Some(id) = entry["name"].as_str().and_then(|name| name.strip_prefix("models/")) else {
                        continue;
                    };
                    if !gemini_model(id)
                        || !entry["supportedGenerationMethods"]
                            .as_array()
                            .is_some_and(|methods| methods.iter().any(|method| method == "generateContent"))
                    {
                        continue;
                    }
                    models.push(json!({"id":id, "display_name":entry["displayName"],
                        "context_length":entry["inputTokenLimit"], "max_completion_tokens":entry["outputTokenLimit"],
                        "thinking":crate::thinking::gemini_capabilities(
                            entry["baseModelId"].as_str().unwrap_or(id), entry["thinking"].as_bool())}));
                }
                next = string(&value, "nextPageToken");
                if next.is_none() {
                    return Ok(Some(models));
                }
            }
            Err(Error::Upstream {
                status: 502,
                message: "Gemini model list has too many pages".into(),
                retry_after: None,
            })
        })
    }

    fn import_credentials(&self, value: Value) -> Result<Credentials> {
        super::import_api_key(&value, &["GEMINI_API_KEY", "GOOGLE_API_KEY"])
    }
}

pub struct GeminiOAuth {
    base_url: String,
    token_url: String,
    userinfo_url: String,
    /// Token requests stay on the standard client, which can speak HTTP/2, while Cloud Code calls use HTTP/1.1.
    /// Reference: CLIProxyAPI 0861f9e1, refreshTokenSingleFlight.
    token_client: std::sync::OnceLock<wreq::Client>,
    /// Hosts asked for the quota summary in turn, since the daily host can leave out the Gemini group.
    quota_hosts: Vec<String>,
}

impl Default for GeminiOAuth {
    fn default() -> Self {
        let mut provider = Self::with_endpoints(
            "https://daily-cloudcode-pa.googleapis.com",
            "https://oauth2.googleapis.com/token",
            "https://www.googleapis.com/oauth2/v2/userinfo?alt=json",
        );
        // Reference: Management Center ANTIGRAVITY_QUOTA_URLS.
        provider.quota_hosts.extend(
            ["https://daily-cloudcode-pa.sandbox.googleapis.com", "https://cloudcode-pa.googleapis.com"]
                .map(String::from),
        );
        provider
    }
}

impl GeminiOAuth {
    pub fn with_endpoints(
        base_url: impl Into<String>,
        token_url: impl Into<String>,
        userinfo_url: impl Into<String>,
    ) -> Self {
        let base_url: String = base_url.into().trim_end_matches('/').into();
        Self {
            quota_hosts: vec![base_url.clone()],
            base_url,
            token_url: token_url.into(),
            userinfo_url: userinfo_url.into(),
            token_client: std::sync::OnceLock::new(),
        }
    }

    fn oauth_config(&self) -> OAuthConfig {
        // Reference: CLIProxyAPI BuildUnifiedAuthURLWithPKCE, commit 8a6dcb9b.
        OAuthConfig {
            authorize_url: "https://accounts.google.com/o/oauth2/v2/auth",
            token_url: self.token_url.clone(),
            client_id: UNIFIED_ID.into(),
            redirect_uri: "http://localhost:51121/oauth-callback",
            redirect_parameter: "redirect_uri",
            scope: "https://www.googleapis.com/auth/flexible-api",
            refresh_scope: None,
            resource: None,
            encoding: Encoding::Form,
            token_state: false,
            extra_authorize: vec![("access_type".into(), "offline".into()), ("prompt".into(), "consent".into())],
        }
    }

    fn account_request(&self, client: &wreq::Client, path: &str, credentials: &Credentials) -> wreq::RequestBuilder {
        self.host_request(client, &self.base_url, path, credentials)
    }

    fn host_request(
        &self,
        client: &wreq::Client,
        host: &str,
        path: &str,
        credentials: &Credentials,
    ) -> wreq::RequestBuilder {
        tracked(client.post(format!("{host}/v1internal:{path}")), credentials)
            .bearer_auth(credentials.access_token.expose())
            .header("user-agent", USER_AGENT)
            .header("content-type", "application/json")
            .timeout(Duration::from_secs(30))
    }

    async fn discover_project(&self, client: &wreq::Client, credentials: &Credentials) -> Result<String> {
        // Reference: CLIProxyAPI AntigravityAuth.doLoadCodeAssist and onboardUserWithEndpoint, commit b90c5a58.
        let value = code_assist(
            self.account_request(client, "loadCodeAssist", credentials)
                .json(&json!({"metadata":{"ideType":"ANTIGRAVITY"},"mode":"FULL_ELIGIBILITY_CHECK"}))
                .send()
                .await
                .map_err(Error::Transport)?,
        )
        .await?;
        if let Some(project) = project(&value) {
            return Ok(project);
        }
        if value["currentTier"]["id"].as_str().is_some_and(|tier| tier != "free-tier") {
            return Err(Error::Authentication(
                "this Google account needs a configured Cloud project for its paid Code Assist tier".into(),
            ));
        }
        let tier =
            value["allowedTiers"].as_array().and_then(|tiers| tiers.iter().find(|tier| tier["id"] == "free-tier"));
        if tier.is_none() && value["allowedTiers"].as_array().is_some_and(|tiers| !tiers.is_empty()) {
            return Err(Error::Authentication(
                "this Google account has no free Code Assist tier; a project must be configured in its credential file"
                    .into(),
            ));
        }
        // A free-tier onboarding can assign a managed project. Paid tiers may activate billing and are never started.
        // The Hub posts once and then polls the operation it gets back, since a second post could start another
        // onboarding. Reference: CLIProxyAPI onboardUserAtBaseURL and onboardPollingConfig, commit b90c5a58.
        let mut operation = code_assist(
            self.account_request(client, "onboardUser", credentials)
                .json(&json!({"tierId":"free-tier","metadata":{"ideType":"ANTIGRAVITY"}}))
                .send()
                .await
                .map_err(Error::Transport)?,
        )
        .await?;
        for _ in 0..30 {
            if operation["done"] == true {
                return project(&operation["response"]).ok_or_else(|| {
                    Error::Authentication("Google Code Assist returned no project after free-tier onboarding".into())
                });
            }
            let url =
                operation["name"].as_str().and_then(|name| operation_url(&self.base_url, name)).ok_or_else(|| {
                    Error::Authentication("Google Code Assist onboarding returned no operation to follow".into())
                })?;
            tokio::time::sleep(Duration::from_secs(1)).await;
            operation = code_assist(
                tracked(client.get(url), credentials)
                    .bearer_auth(credentials.access_token.expose())
                    .header("user-agent", USER_AGENT)
                    .timeout(Duration::from_secs(30))
                    .send()
                    .await
                    .map_err(Error::Transport)?,
            )
            .await?;
        }
        Err(Error::Authentication("Google Code Assist free-tier onboarding did not finish".into()))
    }

    async fn identity(&self, client: &wreq::Client, credentials: &mut Credentials) {
        if credentials.email.is_some() {
            credentials.account_id = credentials.email.as_ref().map(|email| email.to_ascii_lowercase());
            return;
        }
        let response = client
            .get(&self.userinfo_url)
            .bearer_auth(credentials.access_token.expose())
            .timeout(Duration::from_secs(15))
            .send()
            .await;
        if let Ok(response) = response
            && let Ok(value) = super::json(response).await
        {
            credentials.email = string(&value, "email");
            credentials.account_id = credentials.email.as_ref().map(|email| email.to_ascii_lowercase());
        }
    }

    /// Each Google grant stays with the installed client that exchanged the authorization code.
    async fn token(&self, client: &wreq::Client, unified: bool, params: &[(&'static str, &str)]) -> Result<Value> {
        let client = match self.token_client.get() {
            Some(client) => client,
            None => match crate::transport::client(crate::transport::Profile::Standard) {
                Ok(standard) => self.token_client.get_or_init(|| standard),
                Err(_) => client,
            },
        };
        let (id, secret) = if unified { (UNIFIED_ID, UNIFIED_SECRET) } else { (CLIENT_ID, CLIENT_SECRET) };
        let mut form =
            std::collections::BTreeMap::from([("client_id", id.to_string()), ("client_secret", secret.to_string())]);
        form.extend(params.iter().map(|(name, value)| (*name, value.to_string())));
        oauth::request_token(client, &self.oauth_config(), &form).await
    }

    /// Renews a grant. A Unified refresh names its scopes, and one that an organization's policy refuses is asked
    /// again without `aicode`, as a business account's always is. Google does not spend the refresh token on a
    /// refusal. Reference: CLIProxyAPI 2ce2c934c, ExchangeAntigravityGrantForMetadata. Its `aicode_scope_granted`
    /// flag only skips the first of the two requests, so proxi does not keep it.
    async fn renew(&self, client: &wreq::Client, credentials: &Credentials, refresh: &Secret) -> Result<Value> {
        let grant = [("grant_type", "refresh_token"), ("refresh_token", refresh.expose())];
        let Some(track) = track(credentials) else { return self.token(client, false, &grant).await };
        let ask = async |scopes: &[&str]| {
            let scope = scopes.join(" ");
            self.token(client, true, &[grant[0], grant[1], ("scope", &scope)]).await
        };
        let narrow = &UNIFIED_SCOPES[..UNIFIED_SCOPES.len() - 1];
        if track == BUSINESS {
            return ask(narrow).await;
        }
        match ask(&UNIFIED_SCOPES).await {
            Err(error)
                if oauth::refusal_code(&error)
                    .is_some_and(|code| SCOPE_REFUSALS.contains(&code.trim().to_ascii_lowercase().as_str())) =>
            {
                tracing::warn!("Google refused the aicode scope; refreshing without it");
                ask(narrow).await
            }
            result => result,
        }
    }
}

impl Provider for GeminiOAuth {
    fn id(&self) -> &'static str {
        "gemini-oauth"
    }
    fn label(&self) -> &'static str {
        "Google Gemini (Antigravity)"
    }
    fn client_version(&self) -> Option<String> {
        Some(concat!(release!(), "+", changelist!()).into())
    }

    /// Antigravity's catalog names every model the account may use, and marks those its plan leaves out. Reference:
    /// CLIProxyAPI applyAntigravityModelHints.
    fn lists_every_model(&self) -> bool {
        true
    }
    fn http_profile(&self) -> crate::transport::Profile {
        crate::transport::Profile::Http1
    }
    fn format(&self) -> Upstream {
        Upstream::Gemini
    }
    fn accepts_model(&self, model: &str) -> bool {
        gemini_model(model)
    }
    fn handles(&self, operation: Operation) -> bool {
        matches!(operation, Operation::Generate | Operation::CountTokens | Operation::Compact)
    }
    /// A Responses compaction asks for a summary, which `output` seals into a capsule. Reference: CLIProxyAPI 760ed40e.
    fn upstream_operation(&self, operation: Operation) -> Operation {
        if operation == Operation::Compact { Operation::Generate } else { operation }
    }
    fn input(&self, source: Format, operation: Operation, body: &Value) -> Result<Option<Value>> {
        let compact = source == Format::Responses && operation == Operation::Compact;
        compact.then(|| crate::compaction::summary(body.clone())).transpose()
    }

    fn prepare(&self, request: Request<'_>, credentials: &Credentials) -> Result<PreparedRequest> {
        let _ = model_path(request.model)?;
        let project =
            credentials.project_id.as_deref().filter(|project| !project.trim().is_empty()).ok_or_else(|| {
                Error::Authentication("Google Code Assist account has no project ID; refresh or sign in again".into())
            })?;
        let action = match request.operation {
            Operation::Generate if request.stream => "streamGenerateContent?alt=sse",
            Operation::Generate => "generateContent",
            Operation::CountTokens => "countTokens",
            _ => return Err(Error::InvalidRequest("Gemini does not support this operation".into())),
        };
        let mut headers = HeaderMap::new();
        insert(&mut headers, "authorization", &format!("Bearer {}", credentials.access_token.expose()))?;
        insert(&mut headers, "content-type", "application/json")?;
        insert(&mut headers, "user-agent", USER_AGENT)?;
        if let Some(track) = track(credentials) {
            insert(&mut headers, TRACK, track)?;
        }
        insert(&mut headers, "accept", if request.stream { "text/event-stream" } else { "application/json" })?;
        // Reference: CLIProxyAPI geminiToAntigravity and AntigravityExecutor.CountTokens, commit 9717e325.
        let mut inner = request.body;
        merge_aliases(&mut inner);
        let variant = thinking_variant(request.model, &mut inner, request.listed);
        let model = variant.as_deref().unwrap_or(request.model);
        if request.native {
            group_native_function_responses(&mut inner);
        }
        content_boundaries(&mut inner, request.operation == Operation::Generate);
        schema::private_request(&mut inner, model)?;
        // Antigravity takes the protobuf enum names, or their numbers, whether it generates or counts. Reference:
        // CLIProxyAPI 127c50bc, 07dea1d0, and normalizeAntigravityV1InternalThinkingLevelDoc in 0d88003c.
        if let Some(level) = inner
            .get_mut("generationConfig")
            .and_then(|config| config.get_mut("thinkingConfig"))
            .and_then(|thinking| thinking.get_mut("thinkingLevel"))
            && let Some(name) = level.as_str().map(str::trim)
        {
            *level = match name.parse::<i64>() {
                Ok(number) => number.into(),
                Err(_) => name.to_ascii_uppercase().into(),
            };
        }
        let body = if request.operation == Operation::CountTokens {
            if let Some(object) = inner.as_object_mut() {
                // Reference: CLIProxyAPI AntigravityExecutor.CountTokens, commit f5d017af.
                for key in [
                    "safetySettings",
                    "safety_settings",
                    "toolConfig",
                    "tool_config",
                    "labels",
                    "sessionId",
                    "session_id",
                    "stream",
                ] {
                    object.remove(key);
                }
            }
            normalize_antigravity_request(&mut inner);
            // Reference: CLIProxyAPI fb989e5f.
            inner["model"] = format!("models/{model}").into();
            json!({"request":inner})
        } else {
            if let Some(object) = inner.as_object_mut() {
                object.remove("safetySettings");
                object.remove("safety_settings");
            }
            // Reference: CLIProxyAPI ba4ca1c2.
            if let Some(config) = inner.get_mut("generationConfig").and_then(Value::as_object_mut) {
                config.remove("maxOutputTokens");
                config.remove("max_output_tokens");
            }
            // Reference: CLIProxyAPI stripAntigravityServerSideToolInvocations (9717e325) and ba4ca1c2.
            for config_key in ["toolConfig", "tool_config"] {
                let empty = inner.get_mut(config_key).and_then(Value::as_object_mut).is_some_and(|config| {
                    config.remove("includeServerSideToolInvocations");
                    config.remove("include_server_side_tool_invocations");
                    config.is_empty()
                });
                if empty && let Some(object) = inner.as_object_mut() {
                    object.remove(config_key);
                }
            }
            let image = model.contains("image");
            let search = !image && search_only(&mut inner) && searches(model, request.model);
            if search {
                web_search(&mut inner);
            } else {
                drop_search(&mut inner);
            }
            normalize_antigravity_request(&mut inner);
            let incoming = inner["sessionId"]
                .as_str()
                .or_else(|| inner["session_id"].as_str())
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(String::from);
            if let Some(object) = inner.as_object_mut() {
                object.remove("session_id");
            }
            let client = request.client_session.then_some(request.session_id);
            // Image and search requests carry a session only when the client sent one. Reference: CLIProxyAPI
            // geminiToAntigravityDocForAuth, commit 14e12fb5.
            if !(image || search) || incoming.is_some() {
                inner["sessionId"] = session_id(&inner, client, incoming.as_deref(), credentials).into();
            }
            let mut body = json!({"model":model,"project":project,"userAgent":"antigravity",
                "requestType":if image { "image_gen" } else if search { "web_search" } else { "agent" },
                "request":inner});
            if image {
                body["requestId"] =
                    format!("image_gen/{}/{}/12", chrono::Utc::now().timestamp_millis(), uuid::Uuid::new_v4()).into();
            } else if !search {
                body["requestId"] = format!("agent-{}", uuid::Uuid::new_v4()).into();
            }
            body
        };
        Ok(PreparedRequest { url: format!("{}/v1internal:{action}", self.base_url), headers, body, restore: None })
    }

    fn output(&self, operation: Operation, mut value: Value, model: &str, _body: &Value) -> Result<Value> {
        match operation {
            Operation::Generate => Ok(value.get_mut("response").map(Value::take).unwrap_or(value)),
            Operation::CountTokens => count_tokens_output(value),
            Operation::Compact => crate::compaction::finish(value, model),
            _ => Ok(value),
        }
    }

    fn classify(&self, status: u16, headers: &HeaderMap, body: &Value) -> Failure {
        classify(status, headers, body, true)
    }
    fn asks_again(&self, status: u16, headers: &HeaderMap, body: &Value, tried: u32) -> Option<Duration> {
        transient::Missing::read(status, headers, body)?.again(tried)
    }
    fn denied(&self, _status: u16, body: &Value) -> Option<super::Denied> {
        denied(body)
    }
    fn repair(&self, status: u16, error: &Value, body: &Value) -> Option<Value> {
        without_signatures(status, error, body)
    }

    fn list_models<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
    ) -> BoxFuture<'a, Result<Option<Vec<Value>>>> {
        Box::pin(async move {
            // Reference: CLIProxyAPI Service.probeAntigravityModelCapabilityHints, commit 9717e325.
            let project = credentials
                .project_id
                .as_deref()
                .ok_or_else(|| Error::Authentication("Google Code Assist account has no project ID".into()))?;
            let value = super::json(
                self.account_request(client, "fetchAvailableModels", credentials)
                    .json(&json!({"project":project}))
                    .send()
                    .await
                    .map_err(Error::Transport)?,
            )
            .await?;
            let models = value["models"].as_object().ok_or_else(|| Error::Upstream {
                status: 502,
                message: "Google Code Assist returned no model catalog".into(),
                retry_after: None,
            })?;
            let enabled = |id: &str| models.get(id).is_some_and(available);
            // The catalog names the models that serve dedicated search requests. Without that list, search support
            // stays unknown. A thinking group's member supports search when the catalog names it or its group.
            // Reference: CLIProxyAPI parseAntigravityModelCapabilityHints and antigravityThinkingWebSearch, a5f818fb.
            let search_ids = value["webSearchModelIds"].as_array().map(|ids| {
                ids.iter().filter_map(Value::as_str).map(str::trim).collect::<std::collections::HashSet<_>>()
            });
            let groups = value["groupedModels"].as_object();
            let search = |id: &str| {
                let ids = search_ids.as_ref()?;
                let group = groups.into_iter().flatten().map(|(group, _)| group.as_str()).find(|group| {
                    id.strip_prefix(*group).and_then(|rest| rest.strip_prefix('-')).and_then(Level::parse).is_some()
                });
                Some(ids.contains(id) || group.is_some_and(|group| ids.contains(group)))
            };
            let mut listed = models
                .iter()
                .filter(|(id, _)| gemini_model(id) && enabled(id))
                .map(|(id, model)| {
                    json!({"id":id,"display_name":model["displayName"],"web_search":search(id),
                        "thinking":crate::thinking::gemini_capabilities(id, model["thinking"].as_bool())})
                })
                .collect::<Vec<_>>();
            // A thinking group, such as `gemini-3.8-flash`, serves each level as its own member, `gemini-3.8-flash-high`.
            // The group is listed as one model with its members' levels, and `prepare` picks the member.
            // Reference: CLIProxyAPI parseAntigravityThinkingGroups.
            for (group, entry) in value["groupedModels"].as_object().into_iter().flatten() {
                if !gemini_model(group) || models.contains_key(group) {
                    continue;
                }
                let mut levels = entry["supportedThinkingLevels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|level| level["thinkingSuffix"].as_str().and_then(Level::parse))
                    .filter(|level| enabled(&format!("{group}-{}", level.as_str())))
                    .collect::<Vec<_>>();
                levels.sort();
                levels.dedup();
                if levels.is_empty() {
                    continue;
                }
                let mut thinking = crate::thinking::gemini_capabilities(group, Some(true));
                if !thinking.is_object() {
                    thinking = json!({});
                }
                thinking["levels"] = levels.iter().map(|level| level.as_str()).collect::<Vec<_>>().into();
                let web_search = search_ids.as_ref().map(|ids| {
                    ids.contains(group.as_str())
                        || levels.iter().any(|level| ids.contains(format!("{group}-{}", level.as_str()).as_str()))
                });
                listed.push(json!({"id":group,"display_name":entry["displayName"],"thinking":thinking,
                    "variants":levels.iter().map(|level| format!("{group}-{}", level.as_str())).collect::<Vec<_>>(),
                    "web_search":web_search}));
            }
            // Gemini clients that strip effort suffixes send the bare family, such as `gemini-4-neon` for
            // `gemini-4-neon-high`, or `gemini-3.8-flash` for `gemini-3.8-flash-tiered`, so a family the catalog
            // only lists as suffixed variants is listed too. It takes its fields from its preferred variant and its
            // levels from its level variants, and `prepare` picks the variant. A declared thinking group already
            // decides which of its members serve it. Reference: CLIProxyAPI
            // synthesizeAntigravityBareGeminiFamilyModels, commit 99df9c6d.
            let mut families = std::collections::BTreeMap::<&str, (usize, &str, Vec<Level>)>::new();
            for id in models.keys().filter(|id| gemini_model(id) && enabled(id)) {
                let Some((family, suffix, priority)) = bare_family(id) else { continue };
                if models.contains_key(family) || groups.is_some_and(|groups| groups.contains_key(family)) {
                    continue;
                }
                let candidate = families.entry(family).or_insert((priority, id, Vec::new()));
                if priority < candidate.0 {
                    (candidate.0, candidate.1) = (priority, id);
                }
                candidate.2.extend(Level::parse(suffix));
            }
            for (family, (_, base, mut levels)) in families {
                let Some(mut entry) = listed.iter().find(|entry| entry["id"] == base).cloned() else { continue };
                levels.sort();
                if !levels.is_empty() && entry["thinking"].is_object() {
                    entry["thinking"]["levels"] = levels.iter().map(|level| level.as_str()).collect::<Vec<_>>().into();
                }
                let display = entry["display_name"].as_str().map(|name| {
                    let name = name.trim();
                    let stripped = VARIANT_LABELS.iter().find_map(|label| {
                        let start = name.len().checked_sub(label.len())?;
                        (name.is_char_boundary(start) && name[start..].eq_ignore_ascii_case(label))
                            .then(|| name[..start].trim_end())
                    });
                    match stripped.unwrap_or(name) {
                        "" => family.to_string(),
                        _ if name.eq_ignore_ascii_case(base) => family.to_string(),
                        stripped => stripped.to_string(),
                    }
                });
                entry["variants"] = VARIANT_PRIORITY
                    .iter()
                    .map(|suffix| format!("{family}-{suffix}"))
                    .filter(|id| enabled(id))
                    .collect::<Vec<_>>()
                    .into();
                entry["id"] = family.into();
                entry["display_name"] = display.map_or(Value::Null, Value::from);
                listed.push(entry);
            }
            Ok(Some(listed))
        })
    }

    /// The Gemini group's limits from the quota summary. proxi only sends Gemini models to Antigravity, so they are
    /// the account's limits here, and the Claude and GPT group never cools it. Reference: Management Center
    /// fetchAntigravityQuota and buildAntigravityQuotaGroups at 7a66203.
    fn read_usage<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
        _known: Option<&'a crate::usage::Usage>,
    ) -> BoxFuture<'a, Result<Option<crate::usage::Usage>>> {
        Box::pin(async move {
            let project = credentials
                .project_id
                .as_deref()
                .ok_or_else(|| Error::Authentication("Google Code Assist account has no project ID".into()))?;
            let mut windows = None;
            let mut failure = None::<Error>;
            for host in &self.quota_hosts {
                let request = self.host_request(client, host, "retrieveUserQuotaSummary", credentials);
                let result = match request.json(&json!({"project":project})).send().await {
                    Ok(response) => super::json(response).await,
                    Err(error) => Err(Error::Transport(error)),
                };
                match result {
                    Ok(value) => {
                        let found = quota_windows(&value, chrono::Utc::now());
                        let complete = found.is_some();
                        windows = found.or(windows.take()).or(Some(Vec::new()));
                        if complete {
                            break;
                        }
                    }
                    // A refused account is the clearest answer, so a later host's failure does not hide it.
                    Err(error) if matches!(failure, Some(Error::Upstream { status: 403 | 404, .. })) => drop(error),
                    Err(error) => failure = Some(error),
                }
            }
            match windows {
                Some(windows) => {
                    Ok(Some(crate::usage::Usage { windows, observed: Some(chrono::Utc::now()), ..Default::default() }))
                }
                None => Err(failure.unwrap_or_else(|| Error::Configuration("no Antigravity quota host".into()))),
            }
        })
    }

    fn import_credentials(&self, value: Value) -> Result<Credentials> {
        if !matches!(value["type"].as_str(), Some("antigravity" | "gemini-oauth")) {
            return Err(Error::Authentication("credential file belongs to another provider".into()));
        }
        let credentials = Credentials {
            access_token: Secret::new(string(&value, "access_token").unwrap_or_default()),
            refresh_token: string(&value, "refresh_token").map(Secret::new),
            expires_at: timestamp(&value["expired"]).or_else(|| timestamp(&value["expires_at"])),
            email: string(&value, "email"),
            account_id: string(&value, "email").map(|email| email.to_ascii_lowercase()),
            client_id: imported_unified(&value).then(|| UNIFIED_ID.into()),
            account_track: string(&value, "account_track")
                .map(|track| track.trim().to_ascii_lowercase())
                .filter(|track| track == BUSINESS),
            project_id: string(&value, "project_id").and_then(|project| project_id(&project)),
            ..Credentials::default()
        };
        credentials.validate()?;
        Ok(credentials)
    }

    fn oauth(&self) -> Option<OAuthConfig> {
        Some(self.oauth_config())
    }
    fn needs_credential_update(&self, credentials: &Credentials) -> bool {
        credentials.needs_refresh() || credentials.project_id.is_none() || credentials.email.is_none()
    }
    fn refresh<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
        force: bool,
    ) -> BoxFuture<'a, Result<Credentials>> {
        Box::pin(async move {
            let rotated = force || credentials.needs_refresh();
            let mut updated = if rotated {
                let refresh = credentials
                    .refresh_token
                    .as_ref()
                    .ok_or_else(|| Error::Authentication("Google account has no refresh token".into()))?;
                let tokens = self.renew(client, credentials, refresh).await?;
                parse_tokens(&tokens, Some(credentials))?
            } else {
                credentials.clone()
            };
            self.identity(client, &mut updated).await;
            if updated.project_id.is_none() {
                match self.discover_project(client, &updated).await {
                    Ok(project) => updated.project_id = Some(project),
                    Err(_) if rotated => {
                        // A refresh may rotate its token. Persist the new grant even if project lookup fails.
                        tracing::warn!("Google Code Assist project lookup failed after token refresh; will retry");
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(updated)
        })
    }
    fn exchange<'a>(
        &'a self,
        client: &'a wreq::Client,
        authorization: &'a oauth::Authorization,
        verifier: &'a str,
        _state: &'a str,
    ) -> BoxFuture<'a, Result<Credentials>> {
        Box::pin(async move {
            let tokens = self
                .token(
                    client,
                    true,
                    &[
                        ("grant_type", "authorization_code"),
                        ("code", &authorization.code),
                        ("code_verifier", verifier),
                        ("redirect_uri", self.oauth_config().redirect_uri),
                    ],
                )
                .await?;
            let mut credentials = parse_tokens(&tokens, None)?;
            credentials.client_id = Some(UNIFIED_ID.into());
            // The initial grant can contain only flexible-api. Exchange it once before discovery.
            let scopes = tokens["scope"].as_str().unwrap_or_default();
            if let Some(refresh) = &credentials.refresh_token
                && !UNIFIED_SCOPES[..2].iter().all(|required| scopes.split_whitespace().any(|scope| scope == *required))
            {
                let broad = self.renew(client, &credentials, refresh).await?;
                credentials = parse_tokens(&broad, Some(&credentials))?;
            }
            self.identity(client, &mut credentials).await;
            if credentials.email.is_none() {
                return Err(Error::Authentication("Google sign-in returned no account email".into()));
            }
            credentials.project_id = Some(self.discover_project(client, &credentials).await?);
            Ok(credentials)
        })
    }
}

/// Antigravity's own session ID, a signed 64-bit decimal like the Hub sends, scoped to the account so a conversation
/// that moves to another account arrives there as a new session. A `sessionId` the client sent is scoped the same
/// way, and without either, the first user text keeps it stable across turns. CLIProxyAPI hashes with FNV-1a and
/// puts the variable text first so the sign bit varies; SHA-256 already varies it, so proxi keeps SHA-256.
/// Reference: CLIProxyAPI AntigravitySessionIDForAuth, ScopeAntigravitySessionIDForAuth, and
/// generateStableSessionIDFromContentsForAuth, commits 3a24d03c, 18a03e40, 14e12fb5, and 55e5a7ea.
fn session_id(body: &Value, client_session: Option<&str>, incoming: Option<&str>, credentials: &Credentials) -> String {
    use sha2::{Digest, Sha256};
    let account = credentials.account_id.as_deref().unwrap_or_default();
    // A content without a role, or with a null or blank one, is the user's, and a thought is no text of theirs.
    // Reference: CLIProxyAPI isAntigravityUserTurnRole (42436825), isGeminiUserRole (957ac8f3), and 6c779d14.
    let user = |content: &Value| match &content["role"] {
        Value::Null => true,
        Value::String(role) => role.trim().is_empty() || role.trim().eq_ignore_ascii_case("user"),
        _ => false,
    };
    let first_text = || {
        body["contents"].as_array()?.iter().filter(|content| content.is_object() && user(content)).find_map(|content| {
            content["parts"]
                .as_array()?
                .iter()
                .filter(|part| part["thought"] != true)
                .find_map(|part| part["text"].as_str().filter(|text| !text.is_empty()))
        })
    };
    let identity = client_session
        .map(|session| ("session", session))
        .or_else(|| incoming.map(|session| ("explicit-session", session)))
        .or_else(|| first_text().map(|text| ("content", text)));
    let digest: [u8; 8] = match identity {
        Some((kind, value)) => {
            Sha256::digest(format!("proxi\0antigravity\0{kind}\0{account}\0{value}"))[..8].try_into().expect("8 bytes")
        }
        None => *uuid::Uuid::new_v4().as_bytes().first_chunk().expect("8 bytes"),
    };
    i64::from_be_bytes(digest).to_string()
}

/// Whether Google Search is the request's only tool, which Antigravity serves as a dedicated search request. A
/// function-calling mode of NONE, in any spelling or as its ProtoJSON number 3, turns tools off, and is written
/// back as `NONE`. Reference: CLIProxyAPI shouldBuildAntigravityOpenAIWebSearchRequest (28134004) and
/// antigravityToolChoiceModeIsNoneDoc (42436825).
fn search_only(body: &mut Value) -> bool {
    let mut none = false;
    for config_key in ["toolConfig", "tool_config"] {
        for calling_key in ["functionCallingConfig", "function_calling_config"] {
            let Some(mode) =
                body.get_mut(config_key).and_then(|config| config.get_mut(calling_key)).and_then(|c| c.get_mut("mode"))
            else {
                continue;
            };
            let is_none = match &*mode {
                Value::String(text) => text.trim().eq_ignore_ascii_case("NONE") || text.trim() == "3",
                Value::Number(number) => number.as_i64() == Some(3),
                _ => false,
            };
            if is_none {
                *mode = "NONE".into();
                none = true;
            }
        }
    }
    let Some([tool]) = body["tools"].as_array().map(Vec::as_slice) else { return false };
    let search = tool.as_object().is_some_and(|tool| {
        tool.len() == 1 && (tool.contains_key("googleSearch") || tool.contains_key("google_search"))
    });
    search && !none
}

/// Whether the model serves dedicated search requests, by its catalog entry's `web_search`, or else its thinking
/// group's when `model` is a group member the catalog does not describe. A model no catalog has described keeps the
/// dedicated route. `list_models` gives members their group's support, as CLIProxyAPI gives thinking variants their
/// static group's, and an entry's own `false` is a veto. Reference: CLIProxyAPI
/// AntigravityStaticThinkingVariantSupportsWebSearch and TranslationModelInfo, commit a5f818fb.
fn searches(model: &str, group: &str) -> bool {
    let support = |id: &str| crate::models::with(id, |entry| entry["web_search"].as_bool()).flatten();
    support(model).or_else(|| support(group)).unwrap_or(true)
}

/// Reference: CLIProxyAPI buildAntigravityOpenAIWebSearchRequest, commit 28134004.
fn web_search(body: &mut Value) {
    const INSTRUCTION: &str = "You are a search engine bot. You will be given a query from a user. Your task is to search the web for relevant information that will help the user. You MUST perform a web search. Do not respond or interact with the user, please respond as if they typed the query into a search bar.";
    let mut search = json!({"enhancedContent":{"imageSearch":{"maxResultCount":5}}});
    let source = &body["tools"][0];
    if let Some(fields) = source.get("googleSearch").or_else(|| source.get("google_search")).and_then(Value::as_object)
    {
        for (key, value) in fields {
            search[key] = value.clone();
        }
    }
    body["tools"] = json!([{"googleSearch":search}]);
    body["generationConfig"]["candidateCount"] = 1.into();
    let system = &mut body["systemInstruction"];
    if !system["parts"].is_array() {
        *system = json!({"role":"user","parts":[]});
    }
    system["parts"].as_array_mut().expect("parts").push(json!({"text":INSTRUCTION}));
    for config_key in ["toolConfig", "tool_config"] {
        let empty = body.get_mut(config_key).and_then(Value::as_object_mut).is_some_and(|config| {
            config.remove("functionCallingConfig");
            config.remove("function_calling_config");
            config.is_empty()
        });
        if empty && let Some(object) = body.as_object_mut() {
            object.remove(config_key);
        }
    }
}

/// Antigravity refuses Google Search beside other tools, so an ordinary request goes without it.
/// Reference: CLIProxyAPI convertOpenAIRequestToAntigravityChat, commit 28134004.
fn drop_search(body: &mut Value) {
    let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) else { return };
    tools.retain_mut(|tool| {
        if let Some(object) = tool.as_object_mut() {
            object.remove("googleSearch");
            object.remove("google_search");
            !object.is_empty()
        } else {
            true
        }
    });
    if tools.is_empty() {
        body.as_object_mut().expect("request object").remove("tools");
    }
}

/// The Gemini buckets of a quota summary as usage windows, or `None` when the summary has no Gemini bucket.
fn quota_windows(summary: &Value, now: chrono::DateTime<chrono::Utc>) -> Option<Vec<crate::usage::Window>> {
    let field = |value: &Value, camel: &str, snake: &str| {
        let found = &value[camel];
        if found.is_null() { value[snake].clone() } else { found.clone() }
    };
    let mut windows = Vec::new();
    for group in summary["groups"].as_array().into_iter().flatten() {
        let gemini_group = field(group, "displayName", "display_name")
            .as_str()
            .is_some_and(|name| name.to_ascii_lowercase().contains("gemini"));
        for bucket in group["buckets"].as_array().into_iter().flatten() {
            let id = field(bucket, "bucketId", "bucket_id");
            let gemini = match id.as_str() {
                Some(id) => id.to_ascii_lowercase().starts_with("gemini-"),
                None => gemini_group,
            };
            let remaining = match field(bucket, "remainingFraction", "remaining_fraction") {
                Value::Number(number) => number.as_f64(),
                Value::String(text) => text
                    .trim()
                    .strip_suffix('%')
                    .and_then(|percent| percent.trim().parse::<f64>().ok())
                    .map(|percent| percent / 100.0),
                _ => None,
            };
            let length = match bucket["window"].as_str().map(|window| window.trim().to_ascii_lowercase()).as_deref() {
                Some("5h" | "five-hour" | "five_hour") => Duration::from_secs(5 * 3600),
                Some("weekly" | "week") => Duration::from_secs(7 * 86_400),
                _ => continue,
            };
            let Some(remaining) = remaining.filter(|remaining| remaining.is_finite() && gemini) else { continue };
            // A window nobody has started yet has no reset time; it could end no later than a full length away.
            let resets_at = field(bucket, "resetTime", "reset_time")
                .as_str()
                .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
                .map(|time| time.to_utc())
                .unwrap_or_else(|| now + length);
            if !windows.iter().any(|window: &crate::usage::Window| window.length == length) {
                windows.push(crate::usage::Window { used: (1.0 - remaining).clamp(0.0, 1.0), length, resets_at });
            }
        }
    }
    (!windows.is_empty()).then_some(windows)
}

/// Resolve only catalog families. A concrete model keeps its ID even if a sibling has a level suffix.
/// Reference: CLIProxyAPI selectBareGeminiFamilyVariant, commit 99df9c6d.
fn thinking_variant(model: &str, body: &mut Value, listed: &[String]) -> Option<String> {
    if listed.is_empty() {
        return None;
    }
    let generation = body.get("generationConfig").or_else(|| body.get("generation_config"));
    let config = generation.and_then(|g| g.get("thinkingConfig").or_else(|| g.get("thinking_config")));
    let level = config.map(|c| if c["thinkingLevel"].is_null() { &c["thinking_level"] } else { &c["thinkingLevel"] });
    let requested = level
        .and_then(|level| match level {
            Value::String(name) => name.trim().parse::<i64>().ok().map_or_else(|| Level::parse(name), numbered_level),
            level => level.as_i64().and_then(numbered_level),
        })
        .or_else(|| {
            config
                .and_then(|c| c["thinkingBudget"].as_u64().or_else(|| c["thinking_budget"].as_u64()))
                .map(|budget| Level::from_budget(budget.min(u32::MAX.into()) as u32))
        })
        .unwrap_or(Level::High);
    let suffix = std::iter::once(requested.as_str()).chain(VARIANT_PRIORITY).find(|suffix| {
        listed.iter().any(|id| id.strip_prefix(model).and_then(|s| s.strip_prefix('-')) == Some(*suffix))
    })?;
    if suffix == "tiered" {
        return Some(format!("{model}-tiered"));
    }
    let level = Level::parse(suffix)?;
    if let Some(request) = body.as_object_mut() {
        let gen_key = if request.contains_key("generation_config") && !request.contains_key("generationConfig") {
            "generation_config"
        } else {
            "generationConfig"
        };
        let generation = object_at(request, gen_key);
        let thinking_key = if generation.contains_key("thinking_config") && !generation.contains_key("thinkingConfig") {
            "thinking_config"
        } else {
            "thinkingConfig"
        };
        let thinking = object_at(generation, thinking_key);
        thinking.remove("thinkingBudget");
        thinking.remove("thinking_budget");
        thinking.remove("thinking_level");
        thinking.insert("thinkingLevel".into(), level.as_str().into());
    }
    Some(format!("{model}-{}", level.as_str()))
}

/// The variant suffixes a bare Gemini family prefers, most preferred first, when a request names no level it has.
/// Reference: CLIProxyAPI defaultBareGeminiVariantSuffixes, commit 99df9c6d.
const VARIANT_PRIORITY: [&str; 7] = ["high", "medium", "xhigh", "low", "max", "minimal", "tiered"];

/// The display-name endings of a family's variants. Reference: CLIProxyAPI antigravityVariantDisplaySuffixes.
const VARIANT_LABELS: [&str; 8] =
    [" (Minimal)", " (Low)", " (Medium)", " (High)", " (XHigh)", " (Extra High)", " (Max)", " (Tiered)"];

/// The bare family, variant suffix, and the suffix's rank in `VARIANT_PRIORITY` of a suffixed Gemini ID:
/// `gemini-4-neon-high` is `gemini-4-neon` at `high`. Reference: CLIProxyAPI BareGeminiFamilyID, commit 99df9c6d.
fn bare_family(id: &str) -> Option<(&str, &str, usize)> {
    let (family, suffix) = id.rsplit_once('-')?;
    let priority = VARIANT_PRIORITY.iter().position(|candidate| *candidate == suffix)?;
    (family.len() > "gemini-".len() && family.starts_with("gemini-") && !family.ends_with("-tiered"))
        .then_some((family, suffix, priority))
}

/// The level a numeric ProtoJSON `thinkingLevel` stands for. Reference: CLIProxyAPI 34be002e
/// NormalizeThinkingLevelInt.
fn numbered_level(number: i64) -> Option<Level> {
    match number {
        1 => Some(Level::Low),
        2 => Some(Level::Medium),
        3 => Some(Level::High),
        4 => Some(Level::Minimal),
        5 | 7 | 100 => Some(Level::XHigh),
        6 => Some(Level::Max),
        _ => None,
    }
}

/// Puts snake_case generation and thinking settings under their camelCase names before anything reads them, so
/// that a blank or null value under one spelling cannot shadow a real one under the other, and flags such as
/// `include_thoughts` survive. Where both spellings hold a value, camelCase wins. Reference: CLIProxyAPI
/// canonicalizeAICodeThinkingConfigAtDoc and pruneBlankAICodeThinkingLevelAtDoc (42436825), and 69a29897.
fn merge_aliases(body: &mut Value) {
    let Some(request) = body.as_object_mut() else { return };
    merge_alias(request, "generationConfig", "generation_config");
    let Some(generation) = request.get_mut("generationConfig").and_then(Value::as_object_mut) else { return };
    merge_alias(generation, "thinkingConfig", "thinking_config");
    let Some(thinking) = generation.get_mut("thinkingConfig").and_then(Value::as_object_mut) else { return };
    for (camel, snake) in [
        ("thinkingLevel", "thinking_level"),
        ("thinkingBudget", "thinking_budget"),
        ("includeThoughts", "include_thoughts"),
    ] {
        merge_alias(thinking, camel, snake);
    }
}

fn merge_alias(object: &mut serde_json::Map<String, Value>, camel: &str, snake: &str) {
    let blank = |value: &Value| value.is_null() || value.as_str().is_some_and(|text| text.trim().is_empty());
    if object.get(camel).is_some_and(blank) {
        object.remove(camel);
    }
    let Some(alias) = object.remove(snake).filter(|alias| !blank(alias)) else { return };
    match (object.get_mut(camel), alias) {
        (Some(Value::Object(target)), Value::Object(source)) => {
            for (key, value) in source {
                match target.get(&key) {
                    Some(existing) if !blank(existing) => {}
                    _ => {
                        target.insert(key, value);
                    }
                }
            }
        }
        (None, alias) => {
            object.insert(camel.into(), alias);
        }
        _ => {}
    }
}

/// The object at `key`, replacing anything else there.
fn object_at<'a>(parent: &'a mut serde_json::Map<String, Value>, key: &str) -> &'a mut serde_json::Map<String, Value> {
    let value = parent.entry(key).or_insert_with(|| json!({}));
    if !value.is_object() {
        *value = json!({});
    }
    value.as_object_mut().expect("object")
}

fn gemini_model(model: &str) -> bool {
    model.starts_with("gemini-")
        && model.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn model_path(model: &str) -> Result<&str> {
    if gemini_model(model) { Ok(model) } else { Err(Error::InvalidRequest("invalid Gemini model ID".into())) }
}

fn project(value: &Value) -> Option<String> {
    ["cloudaicompanionProject", "cloudaicompanion_project", "projectId", "project"].into_iter().find_map(|key| {
        let id = value[key].as_str().or_else(|| value[key]["id"].as_str())?;
        project_id(id)
    })
}

/// A Cloud project ID without its `projects/` prefix, or `None` for a local workspace placeholder, which names no
/// project upstream. Reference: CLIProxyAPI NormalizeQuotaProjectID and IsLocalAntigravityProjectID, commit 99bc0001.
fn project_id(raw: &str) -> Option<String> {
    let id = raw.trim();
    let id = match id.get(..9) {
        Some(prefix) if prefix.eq_ignore_ascii_case("projects/") => &id[9..],
        _ => id,
    };
    let placeholder = ["outside-of-project", "default-cli-project", "agy-sobi-project"]
        .iter()
        .any(|placeholder| id.eq_ignore_ascii_case(placeholder));
    (!id.is_empty() && !placeholder && !id.chars().any(char::is_control)).then(|| id.into())
}

/// A Code Assist account call's JSON, or its error with what the body says: a wait in its RetryInfo or message for a
/// timeout, rate limit, or outage, and an account refusal, such as a suspension, as an authentication error that
/// keeps the account out of rotation until its login changes. Reference: CLIProxyAPI missingAntigravityProjectIDError,
/// commit 64e7647d.
async fn code_assist(response: wreq::Response) -> Result<Value> {
    let status = response.status().as_u16();
    if (200..300).contains(&status) {
        return super::json(response).await;
    }
    let header = super::header(response.headers(), "retry-after").and_then(super::retry_after);
    let body = crate::auth::oauth::read_body(response, 8 * 1024 * 1024).await?;
    let mut value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    crate::error::redact_value(&mut value);
    let message = super::error_message(&value).map_or_else(|| format!("upstream returned HTTP {status}"), String::from);
    if let Some((reason, _, Denial::Account)) = policy_denial(&value) {
        return Err(Error::Authentication(format!("Google refuses this account ({reason}): {message}")));
    }
    let retry_after = matches!(status, 408 | 429 | 503)
        .then(|| structured_delay(&value).or_else(|| message_delay(&value)))
        .flatten()
        .or(header);
    Err(Error::Upstream { status, message, retry_after })
}

/// The URL that reports on a long-running operation, if its name is a plain resource path under the same host.
/// Reference: CLIProxyAPI buildOnboardLROPollURL, commit b90c5a58.
fn operation_url(base_url: &str, name: &str) -> Option<String> {
    let name = name.trim().trim_start_matches('/');
    let name = name.strip_prefix("v1internal/").unwrap_or(name);
    let valid = name.len() <= 512
        && name.split('/').all(|segment| {
            !matches!(segment, "" | "." | "..")
                && segment.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_.:~".contains(&byte))
        });
    valid.then(|| format!("{base_url}/v1internal/{name}"))
}

/// Whether a catalog entry is one the account may use. Google marks internal and unpublished models in several ways.
/// Reference: CLIProxyAPI unavailableAntigravityCatalogModel, commit bdf40d52.
fn available(model: &Value) -> bool {
    let present = |key: &str| model.get(key).is_some_and(|value| !value.is_null());
    let internal = ["disabled", "isInternal", "is_internal", "internal", "internalOnly", "internal_only"]
        .into_iter()
        .any(|key| present(key) && model[key] != false);
    let withheld = ["authorized", "available", "enabled", "isEnabled", "is_enabled", "public", "isPublic", "is_public"]
        .into_iter()
        .any(|key| present(key) && model[key] != true);
    let visibility = model["visibility"].as_str().map(|text| text.trim().to_ascii_uppercase()).unwrap_or_default();
    !internal && !withheld && matches!(visibility.as_str(), "" | "PUBLIC" | "AUTHORIZED")
}

/// The `error.status` the Gemini format sets on a turn that ended abnormally with no output; keep it equal to
/// `ZERO_OUTPUT` in `formats/gemini.rs`.
const ZERO_OUTPUT: &str = "PROXI_ZERO_OUTPUT";

fn classify(status: u16, headers: &HeaderMap, body: &Value, body_first: bool) -> Failure {
    let error = error_of(body);
    // Google reports a rejected API key as 400, although other accounts can still serve the request.
    if status == 400
        && error["details"]
            .as_array()
            .is_some_and(|details| details.iter().any(|detail| detail["reason"] == "API_KEY_INVALID"))
    {
        return Failure::account(401, None);
    }
    // Antigravity sometimes answers a model it has with a bare 404.
    if body_first && let Some(missing) = transient::Missing::read(status, headers, body) {
        return Failure { retry_after: missing.stated, ..Failure::unsupported_model(status) };
    }
    if status == 404 || (status == 400 && error["status"] == "NOT_FOUND") {
        return Failure::unsupported_model(status);
    }
    // The model answered with nothing, which is not the account's fault. The empty close is a 502 and the abnormal
    // finish a 422, as `formats/gemini.rs` sets them. A real 502 from a gateway still cools the account.
    // Reference: CLIProxyAPI 7e82d0d1.
    if matches!(status, 502 | 422) && error["status"] == ZERO_OUTPUT {
        return Failure::once(status);
    }
    // A policy reason decides before the status does, since Google sends them with several statuses.
    // Reference: CLIProxyAPI 14cc6ad1 and ParseAntigravityPolicyError, commit b90c5a58.
    match policy_denial(body) {
        Some((reason, info, Denial::Account)) => {
            // The sign-in and its tokens still work, but Google refuses inference until the account is reviewed,
            // verified, or made eligible again.
            let appeal = info["metadata"]["appeal_url"].as_str().map(|url| url.split(['?', '#']).next().unwrap_or(url));
            tracing::warn!(reason, appeal_url = appeal.unwrap_or("none"), "Google refuses this account");
            return Failure::suspended(status);
        }
        Some((_, _, Denial::Request)) => return Failure::request(status),
        None => {}
    }
    if status == 400 || status == 422 {
        return Failure::request(status);
    }
    let mut failure = Failure::from_status(status, headers);
    if status == 429 && (error["status"] == "RESOURCE_EXHAUSTED" || capacity_exhausted(body)) {
        failure.scope = Scope::Model;
    }
    if matches!(status, 429 | 503) {
        // Reference: CLIProxyAPI ParseGoogleRetryAfter (ed1c23f9) for the public API, and
        // ParseRetryDelayWithHeaders (84b838e1, ae3d80f7) for Antigravity, where the body's hints come before the
        // header and apply to HTTP 503 capacity responses too.
        let header = failure.retry_after.filter(|delay| !delay.is_zero());
        failure.retry_after = if body_first {
            structured_delay(body).or_else(|| message_delay(body)).or(header)
        } else {
            structured_delay(body).or(header).or_else(|| message_delay(body))
        };
    }
    failure
}

/// The request again without its thought signatures, when Google refused one. A signature only verifies for the
/// account or project that made it, so a conversation that moved to another account carries ones it rejects. Thoughts
/// go with their signatures, and the first call of each parallel group gets the placeholder Gemini accepts instead.
/// Reference: CLIProxyAPI ScrubForeignAntigravityThoughtSignaturesForScopeDoc, commit 26f5bf0f, which tracks each
/// signature's account and strips foreign ones before sending. proxi keeps no signatures of its own, so it strips
/// them only after Google refuses one.
fn without_signatures(status: u16, error: &Value, body: &Value) -> Option<Value> {
    const SKIP_SIGNATURE: &str = "skip_thought_signature_validator";
    if status != 400 {
        return None;
    }
    let text = error.to_string().to_ascii_lowercase();
    // The last one is a function call that carries the signature of a tool call Google ran itself. Reference:
    // CLIProxyAPI 3fd0027d, clearAntigravityReasoningReplayOnInvalidSignature.
    let refusals =
        ["thoughtsignature", "thought signature", "thought_signature", "does not match with tool call context"];
    if !refusals.iter().any(|refusal| text.contains(refusal)) {
        return None;
    }
    let mut repaired = body.clone();
    // Signatures nested in calls, tool results, and a tool result's own parts are as foreign as a part's, in any
    // turn and in the system instruction. Reference: CLIProxyAPI scrubAntigravityPartDoc and
    // scrubAntigravityNestedFunctionResponsePartsDoc, commit 99eb4a3b.
    for key in ["systemInstruction", "system_instruction"] {
        // Indexing would add a missing instruction, and the repair would then always look like a change.
        let parts = repaired.get_mut(key).and_then(|instruction| instruction.get_mut("parts"));
        for part in parts.and_then(Value::as_array_mut).into_iter().flatten() {
            scrub_nested_signatures(part, 0);
        }
    }
    let contents = repaired.get_mut("contents")?.as_array_mut()?;
    for content in contents.iter_mut() {
        for part in content.get_mut("parts").and_then(Value::as_array_mut).into_iter().flatten() {
            scrub_nested_signatures(part, 0);
        }
    }
    for content in contents.iter_mut().filter(|content| content["role"] == "model") {
        let Some(parts) = content.get_mut("parts").and_then(Value::as_array_mut) else { continue };
        parts.retain_mut(|part| {
            let Some(object) = part.as_object_mut() else { return true };
            let signed = object.remove("thoughtSignature").is_some() | object.remove("thought_signature").is_some();
            let thought = object.get("thought") == Some(&Value::Bool(true));
            let carrier = signed && object.len() == 1 && object.get("text").is_some_and(|text| text == "");
            part_call(part).is_some() || !(thought || carrier)
        });
        let mut in_group = false;
        for part in parts.iter_mut() {
            let call = part_call(part).is_some();
            if call && !in_group {
                part["thoughtSignature"] = SKIP_SIGNATURE.into();
            }
            in_group = call;
        }
    }
    contents.retain(|content| content["role"] != "model" || content["parts"].as_array().is_none_or(|p| !p.is_empty()));
    (repaired != *body).then_some(repaired)
}

/// Removes the thought signatures a part carries inside its call, tool result, or `extraContent.google`, and those
/// of a tool result's nested parts down to a bounded depth. The part's own signature is left to the caller.
fn scrub_nested_signatures(part: &mut Value, depth: usize) {
    const CARRIERS: [&str; 8] = [
        "functionCall",
        "function_call",
        "functionResponse",
        "function_response",
        "toolCall",
        "tool_call",
        "toolResponse",
        "tool_response",
    ];
    let Some(object) = part.as_object_mut() else { return };
    for key in CARRIERS {
        let Some(carrier) = object.get_mut(key).and_then(Value::as_object_mut) else { continue };
        carrier.remove("thoughtSignature");
        carrier.remove("thought_signature");
        if depth < 8 && matches!(key, "functionResponse" | "function_response") {
            for nested in carrier.get_mut("parts").and_then(Value::as_array_mut).into_iter().flatten() {
                if let Some(nested_object) = nested.as_object_mut() {
                    nested_object.remove("thoughtSignature");
                    nested_object.remove("thought_signature");
                }
                scrub_nested_signatures(nested, depth + 1);
            }
        }
    }
    for key in ["extraContent", "extra_content"] {
        if let Some(google) =
            object.get_mut(key).and_then(|extra| extra.get_mut("google")).and_then(Value::as_object_mut)
        {
            google.remove("thoughtSignature");
            google.remove("thought_signature");
        }
    }
}

/// Validates a `countTokens` JSON response, rejecting non-objects, in-band errors, and missing or non-integer
/// `totalTokens` instead of returning a bogus `200` with `null`. Reference: CLIProxyAPI 9bce4825.
fn count_tokens_output(value: Value) -> Result<Value> {
    if !value.is_object() {
        return Err(Error::Upstream {
            status: 502,
            message: "Gemini countTokens response is not a JSON object".into(),
            retry_after: None,
        });
    }
    if !value["error"].is_null() {
        let error = &value["error"];
        let status = error["code"].as_u64().filter(|code| (400..=599).contains(code)).unwrap_or(502) as u16;
        let message = error["message"].as_str().unwrap_or("Gemini countTokens request failed").into();
        return Err(Error::Upstream { status, message, retry_after: None });
    }
    let count = value["totalTokens"].as_u64().ok_or_else(|| Error::Upstream {
        status: 502,
        message: "Gemini countTokens response is missing numeric totalTokens".into(),
        retry_after: None,
    })?;
    Ok(json!({"input_tokens": count}))
}

/// Aligns outbound Antigravity requests to the Hub wire format: single-part `user` systemInstruction and `output`
/// keys for string-only function responses. Explicit null systemInstruction values are dropped.
/// Reference: CLIProxyAPI 38067a29 and 0d8d8d08, NormalizeAntigravityRequestDoc.
fn normalize_antigravity_request(body: &mut Value) {
    for key in ["systemInstruction", "system_instruction"] {
        if body.get(key).is_some_and(Value::is_null) {
            if let Some(object) = body.as_object_mut() {
                object.remove(key);
            }
            continue;
        }
        let drop_empty = if let Some(instruction) = body.get_mut(key).and_then(Value::as_object_mut) {
            instruction.insert("role".into(), "user".into());
            if let Some(parts) = instruction.get("parts").and_then(Value::as_array)
                && !parts.is_empty()
                && parts.iter().all(|part| part.get("text").is_some_and(Value::is_string))
            {
                let texts: Vec<&str> =
                    parts.iter().filter_map(|part| part["text"].as_str().filter(|text| !text.is_empty())).collect();
                if texts.is_empty() {
                    true
                } else {
                    instruction.insert("parts".into(), json!([{"text": texts.join("\n\n")}]));
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
        if drop_empty && let Some(object) = body.as_object_mut() {
            object.remove(key);
        }
    }
    for content in body["contents"].as_array_mut().into_iter().flatten() {
        // Native requests arrive unchecked, so a content may not be an object.
        for part in content.get_mut("parts").and_then(Value::as_array_mut).into_iter().flatten() {
            for field in ["functionResponse", "function_response"] {
                if let Some(response) =
                    part.get_mut(field).and_then(|value| value.get_mut("response")).and_then(Value::as_object_mut)
                    && response.len() == 1
                    && response.get("result").is_some_and(Value::is_string)
                    && let Some(result) = response.remove("result")
                {
                    response.insert("output".into(), result);
                }
            }
        }
    }
}

fn part_call(part: &Value) -> Option<&Value> {
    part.get("functionCall").or_else(|| part.get("function_call")).filter(|value| value.is_object())
}

fn part_response(part: &Value) -> Option<&Value> {
    part.get("functionResponse").or_else(|| part.get("function_response")).filter(|value| value.is_object())
}

/// Merges parallel `functionResponse` parts split across consecutive user/function turns into one `user` turn
/// aligned with the preceding model turn's `functionCall` order. Non-response turns/parts encountered in the middle
/// stay in order behind the grouped responses, and empty/non-array/call-bearing turns act as boundaries.
/// Reference: CLIProxyAPI 13e06420, groupGeminiFunctionResponses.
fn group_native_function_responses(body: &mut Value) {
    let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) else { return };
    if contents.len() < 2 {
        return;
    }
    let mut out = Vec::with_capacity(contents.len());
    let mut pending_calls: Vec<(String, String)> = Vec::new();
    let mut collected: Vec<Value> = Vec::new();
    let mut deferred: Vec<Value> = Vec::new();
    let flush = |out: &mut Vec<Value>,
                 pending_calls: &mut Vec<(String, String)>,
                 collected: &mut Vec<Value>,
                 deferred: &mut Vec<Value>| {
        if !collected.is_empty() {
            let responses = std::mem::take(collected);
            let mut used = vec![false; responses.len()];
            let mut ordered = Vec::with_capacity(responses.len());
            for (call_id, call_name) in pending_calls.iter() {
                let picked = (!call_id.is_empty() && !call_name.is_empty())
                    .then(|| {
                        responses.iter().enumerate().position(|(i, part)| {
                            !used[i]
                                && part_response(part).is_some_and(|r| {
                                    r["id"].as_str() == Some(call_id.as_str())
                                        && r["name"].as_str().map(str::trim) == Some(call_name.as_str())
                                })
                        })
                    })
                    .flatten()
                    .or_else(|| {
                        (!call_id.is_empty()).then(|| {
                            responses.iter().enumerate().position(|(i, part)| {
                                !used[i]
                                    && part_response(part).is_some_and(|r| r["id"].as_str() == Some(call_id.as_str()))
                            })
                        })?
                    })
                    .or_else(|| {
                        (!call_name.is_empty()).then(|| {
                            responses.iter().enumerate().position(|(i, part)| {
                                !used[i]
                                    && part_response(part)
                                        .is_some_and(|r| r["name"].as_str().map(str::trim) == Some(call_name.as_str()))
                            })
                        })?
                    });
                if let Some(index) = picked {
                    used[index] = true;
                    ordered.push(responses[index].clone());
                }
            }
            for (index, part) in responses.into_iter().enumerate() {
                if !used[index] {
                    ordered.push(part);
                }
            }
            out.push(json!({"role":"user","parts":ordered}));
        }
        pending_calls.clear();
        out.append(deferred);
    };

    for content in std::mem::take(contents) {
        if !content.is_object() {
            flush(&mut out, &mut pending_calls, &mut collected, &mut deferred);
            out.push(content);
            continue;
        }
        let role = content["role"].as_str().unwrap_or_default();
        if role == "model" {
            flush(&mut out, &mut pending_calls, &mut collected, &mut deferred);
            if let Some(parts) = content["parts"].as_array() {
                for part in parts {
                    if let Some(call) = part_call(part) {
                        pending_calls.push((
                            call["id"].as_str().unwrap_or_default().to_string(),
                            call["name"].as_str().map(str::trim).unwrap_or_default().to_string(),
                        ));
                    }
                }
            }
            out.push(content);
            continue;
        }
        if pending_calls.is_empty() {
            out.push(content);
            continue;
        }
        let valid_parts = content["parts"].as_array().filter(|parts| !parts.is_empty());
        if valid_parts.is_none() || valid_parts.is_some_and(|parts| parts.iter().any(|part| part_call(part).is_some()))
        {
            flush(&mut out, &mut pending_calls, &mut collected, &mut deferred);
            out.push(content);
            continue;
        }
        let mut responses = Vec::new();
        let mut others = Vec::new();
        for part in content["parts"].as_array().expect("checked array") {
            if part_response(part).is_some() {
                responses.push(part.clone());
            } else {
                others.push(part.clone());
            }
        }
        if responses.is_empty() {
            deferred.push(content);
            continue;
        }
        collected.extend(responses);
        if !others.is_empty() {
            let mut copy = content;
            copy["parts"] = Value::Array(others);
            deferred.push(copy);
        }
    }
    flush(&mut out, &mut pending_calls, &mut collected, &mut deferred);
    *contents = out;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Denial {
    /// Google refuses the account itself, so it leaves rotation until its login changes.
    Account,
    /// Google refuses this request on any account, such as an unsupported client or a required AI policy.
    Request,
}

/// The reason, ErrorInfo and kind of a policy refusal in an error body, preferring an account refusal.
///
/// Reference: CLIProxyAPI classifyAntigravityPolicyReason and VisitGoogleRPCErrorInfo, commits b90c5a58 and
/// d41b2b83. Deviations: CLIProxyAPI also ends the request on `TOS_VIOLATION` and `VALIDATION_REQUIRED` and pauses
/// the pool (e96d4c48), but other accounts stay usable, so proxi tries them. Expired-token and API-key reasons are
/// left to the 401 refresh and `API_KEY_INVALID` handling, and spend or credit reasons to the quota cooldowns, since
/// proxi never uses paid credits.
fn policy_denial(body: &Value) -> Option<(&'static str, &Value, Denial)> {
    const ACCOUNT: &[&str] = &[
        "TOS_VIOLATION",
        // Reference: CLIProxyAPI 720de54a.
        "TOS_VIOLATION_CONTACT_SUPPORT",
        "WORKSPACE_TOS_VIOLATION_CONTACT_SUPPORT",
        "VALIDATION_REQUIRED",
        "ACCOUNT_SUSPENDED",
        "SERVICE_SUSPENDED",
        "USER_SUSPENDED",
        "ACCOUNT_DISABLED",
        "USER_DISABLED",
        "PROJECT_DISABLED",
        "GEMINI_ENTERPRISE_LICENSE_NOT_VALID",
        "GEMINI_ENTERPRISE_LICENSE_REQUIRED",
        "INELIGIBLE_ACCOUNT",
        "INELIGIBLE_BYOM_DOWNGRADE",
        "ACCOUNT_NOT_ELIGIBLE_FOR_FREE_TIER",
        "BILLING_DISABLED",
        "CONSUMER_INVALID",
        "SERVICE_DISABLED",
        "SECURITY_POLICY_VIOLATED",
        "ACCOUNT_STATE_INVALID",
        "USER_PROJECT_DENIED",
    ];
    const REQUEST: &[&str] =
        &["UNSUPPORTED_CLIENT", "AI_POLICY_REQUIRED", "AI_POLICY_SOFT_BLOCK_BANNER", "AI_POLICY_SOFT_BLOCK_CLI"];
    let roots = match body.as_array() {
        Some(items) => items.iter().collect::<Vec<_>>(),
        None => vec![body],
    };
    let mut found = None;
    for info in roots
        .into_iter()
        .flat_map(|root| [&root["error"]["details"], &root["response"]["error"]["details"], &root["details"]])
        .filter_map(Value::as_array)
        .flatten()
        .filter(|detail| detail["@type"] == "type.googleapis.com/google.rpc.ErrorInfo")
    {
        let reason = info["reason"].as_str().map(|reason| reason.trim().to_ascii_uppercase()).unwrap_or_default();
        // An enforcement ID marks a service suspension whatever reason it carries.
        let enforced = info["metadata"]["service_suspended_enforcement_id"]
            .as_str()
            .is_some_and(|id| !id.trim().is_empty())
            .then_some("SERVICE_SUSPENDED");
        if let Some(reason) = ACCOUNT.iter().find(|known| **known == reason).copied().or(enforced) {
            return Some((reason, info, Denial::Account));
        }
        if found.is_none()
            && let Some(reason) = REQUEST.iter().find(|known| **known == reason)
        {
            found = Some((*reason, info, Denial::Request));
        }
    }
    found
}

/// A terms-of-service suspension as the client sees it once no account is left: a 403 with its appeal link, free of
/// the token Google puts in it. Reference: CLIProxyAPI ParseStructuredTOSViolationBody and
/// BuildErrorResponseBodyWithError, commit 7d3e9b88.
fn denied(body: &Value) -> Option<super::Denied> {
    let (reason, info, Denial::Account) = policy_denial(body)? else { return None };
    if !matches!(reason, "TOS_VIOLATION" | "TOS_VIOLATION_CONTACT_SUPPORT" | "WORKSPACE_TOS_VIOLATION_CONTACT_SUPPORT")
    {
        return None;
    }
    let appeal_url = info["metadata"]["appeal_url"]
        .as_str()
        .map(|url| crate::error::redact_credentials(url.trim()).into_owned())
        .filter(|url| !url.is_empty());
    let message = error_of(body)["message"].as_str().map(str::trim).filter(|message| !message.is_empty()).map_or_else(
        || format!("account suspended for {reason}"),
        |m| crate::error::redact_credentials(m).into_owned(),
    );
    Some(super::Denied { status: 403, code: "tos_violation", reason, message, appeal_url })
}

/// Reference: CLIProxyAPI EnsureGeminiLeadingUserContent, DropGeminiTrailingThoughtOnlyContent,
/// and EnsureGeminiBoundaryUserContent, commits 9717e325 and 389ded43.
fn content_boundaries(body: &mut Value, generate: bool) {
    let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) else { return };
    let empty_user = || json!({"role":"user","parts":[{"text":""}]});
    if contents.first().is_some_and(|content| matches!(content["role"].as_str(), Some("model" | "assistant"))) {
        contents.insert(0, empty_user());
    }
    if !generate {
        return;
    }
    while contents.len() > 1
        && contents.last().is_some_and(|content| {
            content["role"] == "model"
                && content["parts"].as_array().is_some_and(|parts| {
                    !parts.is_empty()
                        && parts.iter().all(|part| {
                            part["thought"] == true && part_call(part).is_none() && part_response(part).is_none()
                        })
                })
        })
    {
        contents.pop();
    }
    if contents.last().is_some_and(|content| {
        content["role"] == "model"
            && content["parts"].as_array().is_some_and(|parts| parts.iter().all(|part| part_response(part).is_none()))
    }) {
        contents.push(empty_user());
    }
}

/// The error of a Google error body. Streaming endpoints wrap it in an array, where it need not be the first element.
/// Reference: CLIProxyAPI 0b5e85c4.
fn error_of(body: &Value) -> &Value {
    if body["error"].is_object() {
        return &body["error"];
    }
    let found = body.as_array().into_iter().flatten().find_map(|element| {
        [&element["error"], &element["response"]["error"]]
            .into_iter()
            .find(|error| error.as_object().is_some_and(|error| !error.is_empty()))
    });
    found.unwrap_or(&body[0]["error"])
}

/// The wait in a RetryInfo detail, or else in an ErrorInfo's quota reset delay, in either field spelling.
/// Reference: CLIProxyAPI 251c401d.
fn structured_delay(body: &Value) -> Option<Duration> {
    let details = error_of(body)["details"].as_array()?;
    let of = |kind: &str| details.iter().filter(|detail| detail["@type"] == kind).find_map(detail_delay);
    of("type.googleapis.com/google.rpc.RetryInfo").or_else(|| of("type.googleapis.com/google.rpc.ErrorInfo"))
}

/// The wait a RetryInfo or ErrorInfo detail states.
fn detail_delay(detail: &Value) -> Option<Duration> {
    let fields = match detail["@type"].as_str()? {
        "type.googleapis.com/google.rpc.RetryInfo" => [&detail["retryDelay"], &detail["retry_delay"]],
        "type.googleapis.com/google.rpc.ErrorInfo" => {
            [&detail["metadata"]["quotaResetDelay"], &detail["metadata"]["quota_reset_delay"]]
        }
        _ => return None,
    };
    fields.into_iter().find_map(|value| value.as_str().and_then(google_duration))
}

/// A wait the error message states in words, such as "Please retry in 41.2s" or "Resets in 3h", or else one a
/// LocalizedMessage detail states. Reference: CLIProxyAPI parseGoogleMessageRetryDelay, commit 60be7d9e.
fn message_delay(body: &Value) -> Option<Duration> {
    let error = error_of(body);
    let localized = error["details"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|detail| detail["@type"] == "type.googleapis.com/google.rpc.LocalizedMessage")
        .map(|detail| &detail["message"]);
    std::iter::once(&error["message"])
        .chain(localized)
        .filter_map(Value::as_str)
        .find_map(|message| worded_delays(message).next())
}

/// Every wait a message states in words.
fn worded_delays(message: &str) -> impl Iterator<Item = Duration> {
    static WAIT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)\b(?:after|retry\s+in|resets?\s+in)\s+(\d+(?:\.\d+)?(?:h|ms|m|s)(?:\d+(?:\.\d+)?(?:ms|m|s))*)\b",
        )
        .expect("valid pattern")
    });
    WAIT.captures_iter(message).filter_map(|captures| google_duration(&captures[1]))
}

/// Whether Google ran out of capacity for the model, in an ErrorInfo under `error`, `response.error`, or the body's
/// own `details`. Reference: CLIProxyAPI hasAntigravityModelCapacityExhausted, commit a9eeb938.
fn capacity_exhausted(body: &Value) -> bool {
    let roots = match body.as_array() {
        Some(items) => items.iter().collect::<Vec<_>>(),
        None => vec![body],
    };
    roots
        .into_iter()
        .flat_map(|root| [&root["error"]["details"], &root["response"]["error"]["details"], &root["details"]])
        .filter_map(Value::as_array)
        .flatten()
        .filter(|detail| {
            detail["@type"]
                .as_str()
                .is_none_or(|kind| kind.is_empty() || kind == "type.googleapis.com/google.rpc.ErrorInfo")
        })
        .any(|detail| {
            detail["reason"]
                .as_str()
                .is_some_and(|reason| reason.trim().eq_ignore_ascii_case("MODEL_CAPACITY_EXHAUSTED"))
        })
}

/// A positive duration written as Go writes them, such as `41.2s`, `1h30m` or `500ms`.
fn google_duration(text: &str) -> Option<Duration> {
    let mut rest = text.trim().to_ascii_lowercase();
    let mut seconds = 0.0;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit() && c != '.').filter(|&at| at > 0)?;
        let number = rest[..digits].parse::<f64>().ok()?;
        let unit = &rest[digits..];
        let (scale, length) = [("ms", 0.001), ("h", 3600.0), ("m", 60.0), ("s", 1.0)]
            .into_iter()
            .find_map(|(name, scale)| unit.starts_with(name).then_some((scale, name.len())))?;
        seconds += number * scale;
        rest = unit[length..].to_string();
    }
    Duration::try_from_secs_f64(seconds).ok().filter(|delay| !delay.is_zero())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_key_output_is_capped_at_the_listed_model_limit() {
        crate::models::learn(&[json!({"id":"gemini-cap-test","max_completion_tokens":65536})]);
        let credentials = Credentials::api_key("test-key").unwrap();
        let prepare = |tokens: u64| {
            let request = Request {
                model: "gemini-cap-test",
                headers: &HeaderMap::new(),
                body: json!({"contents":[{"role":"user","parts":[{"text":"Hello"}]}],
                    "generationConfig":{"maxOutputTokens":tokens}}),
                stream: false,
                operation: Operation::Generate,
                session_id: "s",
                client_session: true,
                native: false,
                listed: &[],
            };
            GeminiApi::default().prepare(request, &credentials).unwrap().body["generationConfig"]["maxOutputTokens"]
                .clone()
        };
        assert_eq!(prepare(1_048_576), 65536);
        assert_eq!(prepare(1024), 1024);
    }

    #[test]
    fn drop_search_preserves_function_declarations_and_classify_reads_array_errors() {
        let mut body = json!({
            "tools": [
                {"googleSearch": {}, "functionDeclarations": [{"name": "lookup"}]},
                {"google_search": {}}
            ]
        });
        drop_search(&mut body);
        assert_eq!(body["tools"], json!([{"functionDeclarations": [{"name": "lookup"}]}]));

        let quota = classify(429, &HeaderMap::new(), &json!([{"error":{"status":"RESOURCE_EXHAUSTED"}}]), true);
        assert_eq!(quota.scope, Scope::Model);

        let bad_key =
            classify(400, &HeaderMap::new(), &json!([{"error":{"details":[{"reason":"API_KEY_INVALID"}]}}]), false);
        assert_eq!(bad_key.status, 401);
        assert_eq!(bad_key.scope, Scope::Account);
    }

    #[test]
    fn newer_error_shapes_and_numeric_thinking_levels_are_read() {
        let info = |reason: &str| json!({"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":reason});
        let banned = json!({"error":{"code":403,"details":[info("TOS_VIOLATION_CONTACT_SUPPORT")]}});
        assert_eq!(classify(403, &HeaderMap::new(), &banned, false).scope, Scope::Credentials);

        // The error can sit after other elements of a streamed array, and its delay can be snake_case.
        let quota = json!([{"candidates":[]},{"error":{"status":"RESOURCE_EXHAUSTED","details":[
            {"@type":"type.googleapis.com/google.rpc.RetryInfo","retry_delay":"41s"}]}}]);
        let failure = classify(429, &HeaderMap::new(), &quota, true);
        assert_eq!(failure.scope, Scope::Model);
        assert_eq!(structured_delay(&quota), Some(Duration::from_secs(41)));

        assert_eq!(numbered_level(1), Some(Level::Low));
        assert_eq!(numbered_level(100), Some(Level::XHigh));
        assert_eq!(numbered_level(0), None);

        // A native request's contents are unchecked; a malformed one must not panic.
        let mut body = json!({"contents":["text", 7, [], {"role":"user","parts":[{"text":"hi"}]}]});
        normalize_antigravity_request(&mut body);
    }
}
