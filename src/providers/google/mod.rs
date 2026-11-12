//! Google Gemini through the public API or the Antigravity Code Assist subscription.

use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue};
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::{Failure, Kind, Operation, PreparedRequest, Provider, Request, Scope, insert};
use crate::auth::oauth::{self, Encoding, OAuthConfig};
use crate::auth::{Credentials, Secret, parse_tokens, string, timestamp};
use crate::ir::Upstream;
use crate::{Error, Result};

mod schema;

const CLIENT_ID: &str = "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
// Reference: CLIProxyAPI internal/auth/antigravity/constants.go. This is an embedded installed-client credential.
const CLIENT_SECRET: &str = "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";
// Reference: CLIProxyAPI 7c627ffb, which adds the aicode scope the current Antigravity sign-in asks for.
const SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile https://www.googleapis.com/auth/aicode https://www.googleapis.com/auth/cclog https://www.googleapis.com/auth/experimentsandconfigs";
// Reference: CLIProxyAPI misc.AntigravityUserAgent fallback release, commit f72f8bfd.
const USER_AGENT: &str = "antigravity/hub/2.29.0 (aidev_client; os_type=darwin; arch=arm64; cl=1013060670)";
const ONBOARD_USER_AGENT: &str =
    "antigravity/hub/2.29.0 (aidev_client; os_type=darwin; arch=arm64; cl=1013060670) google-api-nodejs-client/10.3.0";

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
        matches!(operation, Operation::Generate | Operation::CountTokens)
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
        content_boundaries(&mut inner, request.operation == Operation::Generate);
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
        classify(status, headers, body)
    }

    fn output(&self, operation: Operation, value: Value, _model: &str, _body: &Value) -> Result<Value> {
        if operation == Operation::CountTokens { Ok(json!({"input_tokens":value["totalTokens"]})) } else { Ok(value) }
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
}

impl Default for GeminiOAuth {
    fn default() -> Self {
        Self::with_endpoints(
            "https://daily-cloudcode-pa.googleapis.com",
            "https://oauth2.googleapis.com/token",
            "https://www.googleapis.com/oauth2/v2/userinfo?alt=json",
        )
    }
}

impl GeminiOAuth {
    pub fn with_endpoints(
        base_url: impl Into<String>,
        token_url: impl Into<String>,
        userinfo_url: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').into(),
            token_url: token_url.into(),
            userinfo_url: userinfo_url.into(),
        }
    }

    fn oauth_config(&self) -> OAuthConfig {
        // Reference: CLIProxyAPI AntigravityAuth.BuildAuthURL, commit 9717e325. PKCE adds protection to the local callback.
        OAuthConfig {
            authorize_url: "https://accounts.google.com/o/oauth2/v2/auth",
            token_url: self.token_url.clone(),
            client_id: CLIENT_ID.into(),
            redirect_uri: "http://localhost:51121/oauth-callback",
            redirect_parameter: "redirect_uri",
            scope: SCOPE,
            refresh_scope: None,
            resource: None,
            encoding: Encoding::Form,
            token_state: false,
            extra_authorize: vec![("access_type".into(), "offline".into()), ("prompt".into(), "consent".into())],
        }
    }

    fn account_request(&self, client: &wreq::Client, path: &str, credentials: &Credentials) -> wreq::RequestBuilder {
        client
            .post(format!("{}/v1internal:{path}", self.base_url))
            .bearer_auth(credentials.access_token.expose())
            .header("user-agent", if path == "onboardUser" { ONBOARD_USER_AGENT } else { USER_AGENT })
            .header("content-type", "application/json")
            .timeout(Duration::from_secs(30))
    }

    async fn discover_project(&self, client: &wreq::Client, credentials: &Credentials) -> Result<String> {
        // Reference: CLIProxyAPI AntigravityAuth.FetchProjectID and OnboardUser, commit 9717e325.
        let value = super::json(
            self.account_request(client, "loadCodeAssist", credentials)
                .json(&json!({"metadata":{"ideType":"ANTIGRAVITY"}}))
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
        let body = json!({"tier_id":"free-tier","metadata":{"ide_type":"ANTIGRAVITY","ide_version":"2.29.0","ide_name":"antigravity"}});
        for attempt in 0..5 {
            let value = super::json(
                self.account_request(client, "onboardUser", credentials)
                    .json(&body)
                    .send()
                    .await
                    .map_err(Error::Transport)?,
            )
            .await?;
            if let Some(project) = project(&value["response"]).or_else(|| project(&value)) {
                return Ok(project);
            }
            if value["done"] == true {
                return Err(Error::Authentication(
                    "Google Code Assist returned no project after free-tier onboarding".into(),
                ));
            }
            if attempt < 4 {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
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

    /// Google wants the client secret with every token request, and does not rotate the refresh token, so a failed
    /// refresh is simply tried again later.
    async fn token(&self, client: &wreq::Client, params: &[(&'static str, &str)]) -> Result<Value> {
        let mut form = std::collections::BTreeMap::from([
            ("client_id", CLIENT_ID.to_string()),
            ("client_secret", CLIENT_SECRET.to_string()),
        ]);
        form.extend(params.iter().map(|(name, value)| (*name, value.to_string())));
        oauth::request_token(client, &self.oauth_config(), &form).await
    }
}

impl Provider for GeminiOAuth {
    fn id(&self) -> &'static str {
        "gemini-oauth"
    }
    fn label(&self) -> &'static str {
        "Google Gemini (Antigravity)"
    }
    fn format(&self) -> Upstream {
        Upstream::Gemini
    }
    fn accepts_model(&self, model: &str) -> bool {
        gemini_model(model)
    }
    fn handles(&self, operation: Operation) -> bool {
        matches!(operation, Operation::Generate | Operation::CountTokens)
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
        insert(&mut headers, "accept", if request.stream { "text/event-stream" } else { "application/json" })?;
        // Reference: CLIProxyAPI geminiToAntigravity and AntigravityExecutor.CountTokens, commit 9717e325.
        let mut inner = request.body;
        content_boundaries(&mut inner, request.operation == Operation::Generate);
        schema::private_request(&mut inner, request.model)?;
        let body = if request.operation == Operation::CountTokens {
            if let Some(object) = inner.as_object_mut() {
                for key in ["safetySettings", "toolConfig", "labels", "sessionId"] {
                    object.remove(key);
                }
            }
            json!({"request":inner})
        } else {
            if let Some(object) = inner.as_object_mut() {
                object.remove("safetySettings");
            }
            if let Some(config) = inner["generationConfig"].as_object_mut() {
                config.remove("maxOutputTokens");
            }
            // Reference: CLIProxyAPI stripAntigravityServerSideToolInvocations, commit 9717e325.
            if let Some(config) = inner.get_mut("toolConfig").and_then(Value::as_object_mut) {
                config.remove("includeServerSideToolInvocations");
                if config.is_empty() {
                    inner.as_object_mut().expect("request object").remove("toolConfig");
                }
            }
            inner["sessionId"] = request.session_id.into();
            let image = request.model.contains("image");
            let request_id = if image {
                format!("image_gen/{}/{}/12", chrono::Utc::now().timestamp_millis(), uuid::Uuid::new_v4())
            } else {
                format!("agent-{}", uuid::Uuid::new_v4())
            };
            json!({"model":request.model,"project":project,"userAgent":"antigravity",
                "requestType":if image { "image_gen" } else { "agent" },
                "requestId":request_id,"request":inner})
        };
        Ok(PreparedRequest { url: format!("{}/v1internal:{action}", self.base_url), headers, body, restore: None })
    }

    fn output(&self, operation: Operation, value: Value, _model: &str, _body: &Value) -> Result<Value> {
        if operation == Operation::Generate {
            Ok(value.get("response").cloned().unwrap_or(value))
        } else if operation == Operation::CountTokens {
            Ok(json!({"input_tokens":value["totalTokens"]}))
        } else {
            Ok(value)
        }
    }

    fn classify(&self, status: u16, headers: &HeaderMap, body: &Value) -> Failure {
        classify(status, headers, body)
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
            Ok(Some(
                models
                    .iter()
                    .filter(|(id, _)| gemini_model(id))
                    .map(|(id, model)| {
                        json!({"id":id,"display_name":model["displayName"],
                        "thinking":crate::thinking::gemini_capabilities(id, model["thinking"].as_bool())})
                    })
                    .collect(),
            ))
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
            project_id: string(&value, "project_id"),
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
                let tokens =
                    self.token(client, &[("grant_type", "refresh_token"), ("refresh_token", refresh.expose())]).await?;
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
                    &[
                        ("grant_type", "authorization_code"),
                        ("code", &authorization.code),
                        ("code_verifier", verifier),
                        ("redirect_uri", self.oauth_config().redirect_uri),
                    ],
                )
                .await?;
            let mut credentials = parse_tokens(&tokens, None)?;
            self.identity(client, &mut credentials).await;
            if credentials.email.is_none() {
                return Err(Error::Authentication("Google sign-in returned no account email".into()));
            }
            credentials.project_id = Some(self.discover_project(client, &credentials).await?);
            Ok(credentials)
        })
    }
}

fn gemini_model(model: &str) -> bool {
    model.starts_with("gemini-")
        && model.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn model_path(model: &str) -> Result<&str> {
    if gemini_model(model) { Ok(model) } else { Err(Error::InvalidRequest("invalid Gemini model ID".into())) }
}

fn project(value: &Value) -> Option<String> {
    ["cloudaicompanionProject", "projectId", "project"]
        .into_iter()
        .find_map(|key| string(value, key).or_else(|| string(&value[key], "id")))
}

fn classify(status: u16, headers: &HeaderMap, body: &Value) -> Failure {
    // Google reports a rejected API key as 400, although other accounts can still serve the request.
    if status == 400
        && body["error"]["details"]
            .as_array()
            .is_some_and(|details| details.iter().any(|detail| detail["reason"] == "API_KEY_INVALID"))
    {
        return Failure::account(401, None);
    }
    if status == 404 || (status == 400 && body["error"]["status"] == "NOT_FOUND") {
        return Failure::unsupported_model(status);
    }
    if status == 400 || status == 422 {
        return Failure::request(status);
    }
    let mut failure = Failure::from_status(status, headers);
    if status == 429 && body["error"]["status"] == "RESOURCE_EXHAUSTED" {
        failure.scope = Scope::Model;
    }
    if status == 429 && failure.retry_after.is_none() {
        // Reference: CLIProxyAPI helps.ParseRetryDelay, commit 9717e325.
        let details = body["error"]["details"].as_array();
        let delay = details
            .into_iter()
            .flatten()
            .find_map(|detail| {
                (detail["@type"] == "type.googleapis.com/google.rpc.RetryInfo")
                    .then(|| detail["retryDelay"].as_str().and_then(google_duration))
                    .flatten()
            })
            .or_else(|| {
                details.into_iter().flatten().find_map(|detail| {
                    (detail["@type"] == "type.googleapis.com/google.rpc.ErrorInfo")
                        .then(|| detail["metadata"]["quotaResetDelay"].as_str().and_then(google_duration))
                        .flatten()
                })
            });
        failure.retry_after = delay;
    }
    failure
}

/// Reference: CLIProxyAPI EnsureGeminiLeadingUserContent, DropGeminiTrailingThoughtOnlyContent,
/// and EnsureGeminiBoundaryUserContent, commit 9717e325.
fn content_boundaries(body: &mut Value, generate: bool) {
    let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) else { return };
    let empty_user = || json!({"role":"user","parts":[{"text":""}]});
    if contents.first().is_some_and(|content| content["role"] == "model") {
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
                            part["thought"] == true
                                && !part["functionCall"].is_object()
                                && !part["functionResponse"].is_object()
                        })
                })
        })
    {
        contents.pop();
    }
    if contents.last().is_some_and(|content| {
        content["role"] == "model"
            && content["parts"]
                .as_array()
                .is_some_and(|parts| parts.iter().all(|part| !part["functionResponse"].is_object()))
    }) {
        contents.push(empty_user());
    }
}

fn google_duration(text: &str) -> Option<Duration> {
    let text = text.trim();
    let (number, scale) = [('s', 1.0), ('m', 60.0), ('h', 3600.0)]
        .iter()
        .find_map(|(unit, scale)| Some((text.strip_suffix(*unit)?, scale)))?;
    Duration::try_from_secs_f64(number.parse::<f64>().ok()? * scale).ok()
}
