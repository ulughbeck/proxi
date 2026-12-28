//! Anthropic providers: the Claude subscription, sent as Claude Code, and the API key. Reference: CLIProxyAPI's
//! Claude executor and CLI fingerprint.

use axum::http::HeaderMap;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::{Operation, PreparedRequest, Provider, Request, header, insert};
use crate::auth::oauth::{self, Encoding, OAuthConfig};
use crate::auth::{Credentials, Secret, claims, parse_tokens, string, timestamp};
use crate::formats::claude::COMMENTARY_SIG;
use crate::ir::{Format, Upstream};
use crate::{Error, Result};

mod alias;
mod betas;
mod cch;
mod cloak;
mod compression;
mod family;
mod policy;
mod usage;

/// The Claude Code version proxi presents as. Anthropic refuses Opus and Sonnet 5.6 to older ones with
/// `claude_code_version_too_old`. Reference: CLIProxyAPI afd38521.
pub const CLAUDE_CODE_VERSION: &str = "2.1.354";
// Claude Code asks for the Console scope when it signs in, but refresh keeps the scope below. Reference: CLIProxyAPI
// ea0b4712.
const AUTHORIZE_SCOPE: &str =
    "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
const SCOPE: &str = "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";

pub struct AnthropicOAuth {
    base_url: String,
    token_url: String,
    dates: cloak::SessionDates,
}

impl Default for AnthropicOAuth {
    fn default() -> Self {
        Self::with_endpoints("https://api.anthropic.com", "https://platform.claude.com/v1/oauth/token")
    }
}

impl AnthropicOAuth {
    pub fn with_endpoints(base_url: impl Into<String>, token_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').into(),
            token_url: token_url.into(),
            dates: cloak::SessionDates::default(),
        }
    }

    fn user_agent(&self) -> String {
        format!("claude-cli/{CLAUDE_CODE_VERSION} (external, cli)")
    }

    /// A request to Claude's account endpoints, as Claude Code sends it.
    fn account_request(
        &self,
        client: &wreq::Client,
        method: wreq::Method,
        path: &str,
        credentials: &Credentials,
    ) -> wreq::RequestBuilder {
        client
            .request(method, format!("{}{path}", self.base_url))
            .bearer_auth(credentials.access_token.expose())
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("user-agent", self.user_agent())
            .timeout(std::time::Duration::from_secs(25))
    }

    /// The OAuth profile lookup, as Claude Code's Axios client sends it. Reference: CLIProxyAPI
    /// applyClaudeOAuthAxiosHeaders, commit f63a925d.
    fn profile_request(&self, client: &wreq::Client, credentials: &Credentials) -> wreq::RequestBuilder {
        client
            .get(format!("{}/api/oauth/profile", self.base_url))
            .header("accept", "application/json, text/plain, */*")
            .header("content-type", "application/json")
            .bearer_auth(credentials.access_token.expose())
            .header("user-agent", "axios/1.15.2")
            .timeout(std::time::Duration::from_secs(20))
    }

    /// Fills in the account from the OAuth profile. After a refresh the old refresh token is already spent, so a
    /// failed lookup keeps the new tokens, and the account looks its identity up again later. Reference: CLIProxyAPI
    /// ClaudeAuth.RefreshTokens.
    async fn profile(&self, client: &wreq::Client, mut credentials: Credentials) -> Credentials {
        if credentials.account_id.is_none() || credentials.email.is_none() {
            let profile = match self.profile_request(client, &credentials).send().await {
                Ok(response) => super::json(response).await,
                Err(error) => Err(Error::Transport(error)),
            };
            match profile {
                Ok(value) => {
                    credentials.account_id = credentials.account_id.or_else(|| string(&value["account"], "uuid"));
                    credentials.email = credentials.email.or_else(|| string(&value["account"], "email"));
                }
                Err(error) => tracing::warn!("could not read the Claude profile: {error}"),
            }
        }
        credentials.device_id = credentials.device_id.or_else(|| Some(random_device_id()));
        credentials
    }
}

impl Provider for AnthropicOAuth {
    fn id(&self) -> &'static str {
        "anthropic-oauth"
    }
    fn quota_source(&self) -> Option<crate::usage::QuotaSource> {
        Some(crate::usage::QuotaSource::Claude)
    }
    fn client_version(&self) -> Option<String> {
        Some(CLAUDE_CODE_VERSION.into())
    }
    fn label(&self) -> &'static str {
        "Anthropic (Claude Pro/Max)"
    }
    fn http_profile(&self) -> crate::transport::Profile {
        crate::transport::Profile::Node
    }
    fn format(&self) -> Upstream {
        Upstream::Claude
    }
    fn accepts_model(&self, model: &str) -> bool {
        model.starts_with("claude-")
    }

    fn upstream_operation(&self, operation: Operation) -> Operation {
        upstream_operation(operation)
    }
    fn input(&self, source: Format, operation: Operation, body: &Value) -> Result<Option<Value>> {
        input(source, operation, body)
    }
    fn output(&self, operation: Operation, value: Value, model: &str, _body: &Value) -> Result<Value> {
        output(operation, value, model)
    }
    fn prepare(&self, request: Request<'_>, credentials: &Credentials) -> Result<PreparedRequest> {
        let count_tokens = request.operation == Operation::CountTokens;
        let path = path(request.operation)?;
        let mut body = request.body;
        let explicit_cache =
            messages_body(&mut body, request.model, request.operation, request.stream, !request.native, true)?;
        let native = request.native
            && header(request.headers, "user-agent").is_some_and(|agent| agent.starts_with("claude-cli/"));
        let session = if native {
            request.session_id.to_string()
        } else {
            cloak::account_session(request.session_id, credentials)
        };
        if count_tokens {
            policy::count_body(&mut body);
        } else {
            if !native {
                policy::sampling(&mut body);
                policy::progress_display(&mut body);
                cloak::cloak_body(&mut body, request.session_id, CLAUDE_CODE_VERSION, &self.dates);
            }
            cloak::identify(&mut body, credentials, &session, native);
            if !native {
                policy::materialize_cache_control(&mut body);
                if !explicit_cache {
                    policy::default_breakpoints(&mut body);
                }
                // Proxi placed the breakpoints, as it does for every translated request and a client without any.
                let owned = !request.native || !explicit_cache;
                if owned && !betas::probe_or_helper(&body) && !betas::subagent(&body) {
                    policy::long_cache(&mut body);
                }
            }
        }
        policy::cache_limits(&mut body, !explicit_cache);
        let mut headers = HeaderMap::new();
        if native {
            // Copy only provider protocol headers. Proxy credentials and hop-by-hop headers never pass through.
            for (name, value) in request.headers {
                if name.as_str().starts_with("x-stainless-")
                    || matches!(
                        name.as_str(),
                        "user-agent"
                            | "accept"
                            | "x-app"
                            | "x-claude-code-session-id"
                            | "x-claude-code-agent-id"
                            | "x-claude-code-parent-agent-id"
                            | "x-claude-code-request-class"
                            | "x-claude-1p-request-class"
                            | "x-claude-code-prompt-id"
                            | "x-claude-code-sandy-plover"
                            | "x-claude-code-agent-type"
                            | "x-claude-code-prev-tool-durations"
                            | "x-claude-code-compaction"
                            | "x-claude-code-context-compacted"
                            | "x-claude-remote-container-id"
                            | "x-claude-remote-session-id"
                            | "x-client-app"
                            | "x-anthropic-additional-protection"
                            | "x-client-request-id"
                            | "anthropic-version"
                            | "anthropic-dangerous-direct-browser-access"
                    )
                {
                    headers.insert(name.clone(), value.clone());
                }
            }
        } else {
            insert(&mut headers, "user-agent", &self.user_agent())?;
            for (name, value) in [
                ("x-app", "cli"),
                ("x-stainless-lang", "js"),
                ("x-stainless-package-version", "0.128.0"),
                ("x-stainless-os", "MacOS"),
                ("x-stainless-arch", "arm64"),
                ("x-stainless-runtime", "node"),
                ("x-stainless-runtime-version", "v26.12.1"),
                ("x-stainless-retry-count", "0"),
                ("x-stainless-timeout", "600"),
                ("anthropic-dangerous-direct-browser-access", "true"),
            ] {
                insert(&mut headers, name, value)?;
            }
        }
        // Claude Code sends a new ID with every request.
        if !headers.contains_key("x-client-request-id") {
            insert(&mut headers, "x-client-request-id", &uuid::Uuid::new_v4().to_string())?;
        }
        if !headers.contains_key("x-claude-code-session-id") {
            insert(&mut headers, "x-claude-code-session-id", &session)?;
        }
        // Claude Code's main-loop requests name their class and carry this list, which subagents and its Haiku helpers
        // leave out. Reference: CLIProxyAPI 704d76b3.
        let helper = betas::probe_or_helper(&body)
            || (native
                && header(request.headers, "anthropic-beta").is_some_and(|betas| !betas.contains("claude-code-")));
        if !count_tokens && !helper {
            let subagent = betas::subagent(&body)
                || header(request.headers, "x-claude-code-agent-id").is_some()
                || header(request.headers, "x-claude-code-parent-agent-id").is_some();
            if !subagent {
                for name in ["x-claude-code-request-class", "x-claude-1p-request-class"] {
                    if !headers.contains_key(name) {
                        insert(&mut headers, name, "main")?;
                    }
                }
            }
            if !headers.contains_key("x-claude-code-sandy-plover") {
                insert(&mut headers, "x-claude-code-sandy-plover", "[]")?;
            }
            if !headers.contains_key("x-claude-code-prompt-id")
                && let Some(prompt) = cloak::prompt_id(&body, &session, credentials)
            {
                insert(&mut headers, "x-claude-code-prompt-id", &prompt)?;
            }
        }
        // Reference: CLIProxyAPI 1fb379b7. Native clients keep their own version and entrypoint.
        let agent = header(&headers, "user-agent").unwrap_or_default().to_owned();
        let version = agent.strip_prefix("claude-cli/").and_then(|ua| ua.split_whitespace().next());
        if !version
            .and_then(|v| v.strip_prefix("2.1."))
            .and_then(|patch| patch.parse::<u32>().ok())
            .is_some_and(|patch| patch >= 345)
        {
            headers.remove("x-claude-1p-request-class");
        }
        if !headers.contains_key("anthropic-version") {
            insert(&mut headers, "anthropic-version", "2023-06-01")?;
        }
        insert(&mut headers, "authorization", &format!("Bearer {}", credentials.access_token.expose()))?;
        insert(&mut headers, "content-type", "application/json")?;
        // Claude Code's SDK asks for JSON even when it streams; the body's `stream` decides. Reference: CLIProxyAPI
        // claude_executor_request.go.
        if !headers.contains_key("accept") {
            insert(&mut headers, "accept", "application/json")?;
        }
        // A request sent as Claude Code names the client's tools as Claude Code's MCP tools are named.
        let restore =
            (!native).then(|| alias::alias_tools(&mut body, client_key(request.headers))).and_then(|aliases| {
                (!aliases.is_empty()).then(|| {
                    std::sync::Arc::new(move |value: &mut Value| alias::restore_value(value, &aliases))
                        as super::Restore
                })
            });
        bind_preserved_thinking(&mut body);
        if !count_tokens {
            let entrypoint = agent
                .split_once("(external, ")
                .and_then(|(_, rest)| rest.split_once(')'))
                .map(|(name, _)| name)
                .filter(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
                .unwrap_or("cli");
            cch::mark(&mut body, version.unwrap_or(CLAUDE_CODE_VERSION), entrypoint);
        }
        let betas = betas::betas(&mut body, request.headers, native, count_tokens);
        insert(&mut headers, "anthropic-beta", &betas)?;
        if !native && !count_tokens {
            cloak::order_keys(&mut body);
        }
        Ok(PreparedRequest { url: format!("{}{path}?beta=true", self.base_url), headers, body, restore })
    }

    fn classify(&self, status: u16, headers: &HeaderMap, body: &Value) -> super::Failure {
        classify(status, headers, body)
    }
    fn repair(&self, status: u16, error: &Value, body: &Value) -> Option<Value> {
        without_foreign_thinking(status, error, body)
    }

    fn import_credentials(&self, value: Value) -> Result<Credentials> {
        // `claude` is CLIProxyAPI's name for these files.
        if let Some(kind) = value["type"].as_str()
            && !matches!(kind, "claude" | "anthropic-oauth")
        {
            return Err(Error::Authentication("credential file belongs to another provider".into()));
        }
        let tokens = value.get("claudeAiOauth").filter(|tokens| tokens.is_object()).unwrap_or(&value);
        let access = string(tokens, "access_token").or_else(|| string(tokens, "accessToken")).unwrap_or_default();
        let credentials = Credentials {
            access_token: Secret::new(access.clone()),
            refresh_token: string(tokens, "refresh_token").or_else(|| string(tokens, "refreshToken")).map(Secret::new),
            expires_at: timestamp(&tokens["expired"])
                .or_else(|| timestamp(&tokens["expires_at"]))
                .or_else(|| timestamp(&tokens["expiresAt"]))
                .or_else(|| timestamp(&claims(&access)["exp"])),
            account_id: string(&value, "account_uuid").or_else(|| string(tokens, "accountUuid")),
            email: string(&value, "email"),
            device_id: value["claude_device_ids"][0]
                .as_str()
                .filter(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .map(String::from)
                .or_else(|| Some(random_device_id())),
            ..Credentials::default()
        };
        credentials.validate()?;
        Ok(credentials)
    }

    fn oauth(&self) -> Option<OAuthConfig> {
        Some(OAuthConfig {
            authorize_url: "https://claude.ai/oauth/authorize",
            token_url: self.token_url.clone(),
            client_id: "9d1c250a-e61b-44d9-88ed-5944d1962f5e".into(),
            redirect_uri: "http://localhost:54545/callback",
            redirect_parameter: "redirect_uri",
            scope: AUTHORIZE_SCOPE,
            refresh_scope: Some(SCOPE),
            resource: None,
            encoding: Encoding::Json,
            token_state: true,
            extra_authorize: vec![("code".into(), "true".into())],
        })
    }

    fn finalize(&self, operation: Operation, body: Vec<u8>) -> Result<Vec<u8>> {
        if operation == Operation::Generate { cch::sign(body) } else { Ok(body) }
    }
    fn compress(&self, config: &crate::config::Config, body: &[u8]) -> Option<(&'static str, Vec<u8>)> {
        compress(config, body)
    }
    fn refused_encoding(&self, status: u16, error: &Value) -> bool {
        compression::refused(status, error)
    }

    /// Reads the OAuth profile, as Claude Code does after sign-in, then the model list. The account works without the
    /// list, so a list that cannot be read is left out.
    fn check<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
    ) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let response = self.profile_request(client, credentials).send().await.map_err(Error::Transport)?;
            let profile = super::json(response).await?;
            let plan = profile["organization"]["organization_type"]
                .as_str()
                .map(|kind| kind.trim_start_matches("claude_").replace('_', " "));
            let identity = super::signed_in(profile["account"]["email"].as_str(), plan.as_deref())
                .unwrap_or_else(|| "profile readable".into());
            let models = match self.list_models(client, credentials).await {
                Ok(Some(models)) => Some(format!("{} models available", models.len())),
                _ => None,
            };
            Ok([Some(identity), models].into_iter().flatten().collect())
        })
    }

    /// Reads the model list with the subscription token, as Claude Code does.
    fn list_models<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
    ) -> BoxFuture<'a, Result<Option<Vec<Value>>>> {
        Box::pin(async move {
            let models = list_models(|| {
                self.account_request(client, wreq::Method::GET, "/v1/models?beta=true", credentials)
                    .header("anthropic-version", "2023-06-01")
            })
            .await?;
            Ok(Some(models))
        })
    }
    fn needs_credential_update(&self, credentials: &Credentials) -> bool {
        credentials.needs_refresh() || credentials.account_id.is_none()
    }

    fn usage_from_headers(&self, headers: &HeaderMap) -> Option<crate::usage::Usage> {
        usage::from_headers(headers)
    }

    /// The usage Claude Code shows in `/usage`, and the account's banked resets. The endpoints are undocumented.
    /// The grant list is read every time, since it says whether each grant can be spent now. Reference: CLIProxyAPI
    /// Management Center claudeUsage.ts and claudeResetGrants.ts.
    fn read_usage<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
        _known: Option<&'a crate::usage::Usage>,
    ) -> BoxFuture<'a, Result<Option<crate::usage::Usage>>> {
        Box::pin(async move {
            let request = self.account_request(client, wreq::Method::GET, "/api/oauth/usage", credentials);
            let value = super::json(request.send().await.map_err(Error::Transport)?).await?;
            let mut usage = usage::from_endpoint(&value).unwrap_or_default();
            usage.report = Some(crate::usage::QuotaReport { usage: value, credits: None });
            let path = "/api/oauth/usage?cedar_ember=1&skip_spend=1";
            let request = self.account_request(client, wreq::Method::GET, path, credentials);
            let grants = match request.send().await {
                Ok(response) => match super::json(response).await {
                    Ok(value) => Some(value),
                    Err(error) => {
                        usage.retry_after = error.retry_after();
                        None
                    }
                },
                Err(_) => None,
            };
            if let Some((resets, usable)) =
                grants.and_then(|value| usage::reset_grants(&value["cedar_ember"], chrono::Utc::now()))
            {
                usage.resets = resets;
                usage.redeemable = Some(usable);
            }
            Ok(Some(usage))
        })
    }

    /// Claims a reset grant for the account's organization. Reference: CLIProxyAPI Management Center
    /// claimClaudeResetGrant.
    fn redeem_reset<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
        id: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let request = self.profile_request(client, credentials);
            let profile = super::json(request.send().await.map_err(Error::Transport)?).await?;
            let organization = profile["organization"]["uuid"]
                .as_str()
                .and_then(|uuid| uuid::Uuid::parse_str(uuid).ok())
                .ok_or_else(|| Error::Upstream {
                    status: 502,
                    message: "the Claude profile names no organization".into(),
                    retry_after: None,
                })?;
            let path = format!("/api/organizations/{organization}/reset_rate_limits");
            let request = self.account_request(client, wreq::Method::POST, &path, credentials).json(&json!({
                "program": "cedar_ember",
                "grant_id": id,
                "request_id": uuid::Uuid::new_v4().to_string(),
            }));
            let value = super::json(request.send().await.map_err(Error::Transport)?).await?;
            match value["result"].as_str() {
                Some("reset" | "already_used") => Ok(()),
                result => Err(Error::Upstream {
                    status: 502,
                    message: format!("Claude did not reset the limits: {}", result.unwrap_or("no answer")),
                    retry_after: None,
                }),
            }
        })
    }

    /// Claude access tokens last about eight hours. Reference: CLIProxyAPI ClaudeAuthenticator.RefreshLead.
    fn refresh_lead(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(4 * 3600))
    }

    fn refresh<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
        force: bool,
    ) -> BoxFuture<'a, Result<Credentials>> {
        Box::pin(async move {
            let credentials = if force || credentials.needs_refresh() {
                let value = oauth::refresh_token(
                    self.http_profile(),
                    &self.oauth().expect("subscription OAuth config"),
                    credentials,
                )
                .await?;
                parse_tokens(&value, Some(credentials))?
            } else {
                credentials.clone()
            };
            Ok(self.profile(client, credentials).await)
        })
    }

    fn exchange<'a>(
        &'a self,
        client: &'a wreq::Client,
        authorization: &'a oauth::Authorization,
        verifier: &'a str,
        state: &'a str,
    ) -> BoxFuture<'a, Result<Credentials>> {
        Box::pin(async move {
            let config = self.oauth().expect("subscription OAuth config");
            let value = oauth::exchange_token(client, &config, &authorization.code, verifier, state).await?;
            Ok(self.profile(client, parse_tokens(&value, None)?).await)
        })
    }
}

/// Responses compaction runs as an ordinary Messages request that returns a summary capsule.
fn upstream_operation(operation: Operation) -> Operation {
    if operation == Operation::Compact { Operation::Generate } else { operation }
}

/// A Responses compaction asks for a summary, which `output` seals into a capsule.
fn input(source: Format, operation: Operation, body: &Value) -> Result<Option<Value>> {
    if source == Format::Responses && operation == Operation::Compact {
        return crate::compaction::summary(body.clone()).map(Some);
    }
    Ok(None)
}

/// Thinking signatures only verify for the account that produced them. After a failover, the conversation
/// continues without the earlier thinking.
fn without_foreign_thinking(status: u16, error: &Value, body: &Value) -> Option<Value> {
    if status != 400 {
        return None;
    }
    let text = error.to_string().to_ascii_lowercase();
    if !(text.contains("signature") && text.contains("thinking")) {
        return None;
    }
    let mut body = body.clone();
    let mut removed = false;
    for message in body["messages"].as_array_mut()?.iter_mut().filter(|message| message["role"] == "assistant") {
        if let Some(blocks) = message["content"].as_array_mut() {
            let thinking = |block: &Value| matches!(block["type"].as_str(), Some("thinking" | "redacted_thinking"));
            // A message of only thinking would become empty, which Anthropic rejects.
            if blocks.iter().any(|block| !thinking(block)) {
                let count = blocks.len();
                blocks.retain(|block| !thinking(block));
                removed |= blocks.len() < count;
            }
        }
    }
    removed.then_some(body)
}

fn output(operation: Operation, value: Value, model: &str) -> Result<Value> {
    if operation == Operation::Compact { crate::compaction::finish(value, model) } else { Ok(value) }
}

/// Reads Anthropic's subscription rate-limit headers. A rejected shared 5-hour or 7-day window covers every model
/// on the account. A rejection only of overage or a model-family window covers only the model. The cooldown runs
/// to the latest reset of the rejected windows, ignoring a billing-period boundary or anything past the 7-day
/// window. Reference: CLIProxyAPI claude_ratelimit.go, including 80809679.
fn classify(status: u16, headers: &HeaderMap, body: &Value) -> super::Failure {
    // An unknown model is `not_found_error` with the message `model: <id>`. Another account may have it.
    if status == 404
        && body["error"]["type"] == "not_found_error"
        && super::error_message(body).is_some_and(|message| message.starts_with("model:"))
    {
        return super::Failure::unsupported_model(status);
    }
    // The account's plan does not cover this request, and its extra usage is off or spent. Another account may
    // be able to serve it.
    let message = super::error_message(body).unwrap_or_default().to_ascii_lowercase();
    if status == 400 && (message.contains("draw from your extra usage") || message.contains("out of extra usage")) {
        return super::Failure::account(status, Some(std::time::Duration::from_secs(3600)));
    }
    // An API key with no credit left gets a plain 400, which would read as a fault in the request. It is a payment
    // failure of the account, so the request moves on and the key rests. Reference: CLIProxyAPI d00267c3.
    if status == 400 && message.starts_with("your credit balance is too low") {
        return super::Failure::account(402, Some(std::time::Duration::from_secs(30 * 60)));
    }
    let mut failure = super::Failure::from_status(status, headers);
    if status != 429 {
        return failure;
    }
    let limit = |name: &str| {
        header(headers, &format!("anthropic-ratelimit-unified-{name}")).map(|value| value.to_ascii_lowercase())
    };
    let status_of = |window: &str| limit(&format!("{window}status")).unwrap_or_default();
    let (unified, five, seven, model_window) = (status_of(""), status_of("5h-"), status_of("7d-"), status_of("7d_oi-"));
    let overage_only = overage_only(&limit, &unified, &five, &seven, &model_window);
    if five == "rejected" || seven == "rejected" || (unified == "rejected" && !overage_only) {
        failure.scope = super::Scope::Account;
    } else if message.contains("fast request rejected")
        || (message.contains("fast") && (message.contains("usage credits") || message.contains("credits are required")))
    {
        // "Usage credits are required for fast mode" refuses the request's `speed`, not the account, which still
        // serves everything else. Trying it elsewhere would cool down every account in turn. Reference: CLIProxyAPI
        // classifyClaudeUpstreamError.
        return super::Failure::request(status);
    }
    let now = chrono::Utc::now();
    let mut deadlines = Vec::new();
    if !overage_only && let Some(after) = failure.retry_after {
        deadlines.extend(chrono::Duration::from_std(after).ok().map(|after| now + after));
    }
    let mut reset = |window: &str, rejected: bool| {
        if rejected {
            deadlines.extend(limit(&format!("{window}reset")).and_then(|text| super::reset_time(&text)));
        }
    };
    reset("5h-", five == "rejected");
    reset("7d-", seven == "rejected");
    reset("7d_oi-", model_window == "rejected" && !overage_only);
    let unified_rejected = !overage_only
        && (unified == "rejected"
            || [&five, &seven, &model_window].iter().any(|status| *status == "rejected")
            || (unified.is_empty() && !allowed(&five) && !allowed(&seven)));
    // With an overage claim, a unified reset equal to the overage reset is the end of the billing period.
    let unified_reset = limit("reset").and_then(|text| super::reset_time(&text));
    let billing_boundary = limit("representative-claim").is_some_and(|claim| claim.contains("overage"))
        && unified_reset.is_some()
        && unified_reset == limit("overage-reset").and_then(|text| super::reset_time(&text));
    // A per-minute limit has its own Retry-After. The unified reset belongs to the plan window, often hours away.
    // Reference: CLIProxyAPI ParseClaudeRateLimitResetForError.
    let per_minute = body["error"]["type"] == "rate_limit_error"
        && ["requests", "input tokens", "output tokens"]
            .iter()
            .any(|kind| message.contains(&format!("exceed the {kind} per minute rate limit")))
        && ["", "5h-", "7d-", "7d_oi-", "overage-"].iter().all(|window| limit(&format!("{window}status")).is_none());
    reset("", unified_rejected && !billing_boundary && !per_minute);
    let latest = deadlines
        .into_iter()
        .filter(|deadline| *deadline > now && *deadline - now <= chrono::Duration::hours(7 * 24 + 1))
        .max();
    // Claude Code shows its own "limit reached" message for a spent plan window when a rejection carries these. A
    // per-minute limit and a window that is not shared by the account do not qualify. Reference: CLIProxyAPI
    // cb70eacf, which synthesizes them for local cooldown answers.
    if failure.scope == super::Scope::Account && !overage_only && !per_minute && latest.is_some() {
        failure.plan_limit = plan_limit_headers(&limit, &[("5h", &five), ("7d", &seven)], latest);
    }
    // A little random slack keeps accounts that share a reset time from all returning in the same second.
    failure.retry_after = latest
        .and_then(|latest| (latest - now).to_std().ok())
        .map(|delay| delay + std::time::Duration::from_secs(rand::random_range(1..=30)));
    failure
}

/// The `anthropic-ratelimit-unified-*` headers for a rejected plan window, rebuilt from parsed values so nothing
/// the upstream sent goes out as received. `reset` is the end of the cooldown.
fn plan_limit_headers(
    limit: &dyn Fn(&str) -> Option<String>,
    windows: &[(&str, &str)],
    reset: Option<chrono::DateTime<chrono::Utc>>,
) -> Vec<(String, String)> {
    let Some(reset) = reset else { return Vec::new() };
    let name = |suffix: &str| format!("anthropic-ratelimit-unified-{suffix}");
    let mut headers = vec![(name("status"), "rejected".to_string()), (name("reset"), reset.timestamp().to_string())];
    let claim = limit("representative-claim").unwrap_or_default();
    let rejected = windows.iter().find(|(_, status)| *status == "rejected").map(|(window, _)| *window);
    let claim = match (claim.as_str(), rejected) {
        ("five_hour" | "seven_day" | "seven_day_opus" | "seven_day_sonnet", _) => Some(claim),
        (_, Some("5h")) => Some("five_hour".into()),
        (_, Some(_)) => Some("seven_day".into()),
        _ => None,
    };
    headers.extend(claim.map(|claim| (name("representative-claim"), claim)));
    for (window, status) in windows {
        let status = match *status {
            "allowed" | "allowed_warning" | "rejected" => *status,
            _ => continue,
        };
        headers.push((name(&format!("{window}-status")), status.into()));
        if let Some(time) = limit(&format!("{window}-reset")).and_then(|text| super::reset_time(&text)) {
            headers.push((name(&format!("{window}-reset")), time.timestamp().to_string()));
        }
        if let Some(used) = limit(&format!("{window}-utilization")).and_then(|text| text.trim().parse::<f64>().ok())
            && used.is_finite()
            && used >= 0.0
        {
            headers.push((name(&format!("{window}-utilization")), used.to_string()));
        }
    }
    headers
}

/// The rejection is about overage or a model-family window while the shared windows still have room. A rejected
/// response that omits the 5h headers entirely, with 7d allowed, is such a case too. Reference: CLIProxyAPI 0130d6f3.
fn overage_only(
    limit: &dyn Fn(&str) -> Option<String>,
    unified: &str,
    five: &str,
    seven: &str,
    model_window: &str,
) -> bool {
    if five == "rejected" || seven == "rejected" {
        return false;
    }
    let claim = limit("representative-claim").unwrap_or_default();
    let overage = model_window == "rejected"
        || limit("overage-status").as_deref() == Some("rejected")
        || limit("overage-disabled-reason").is_some()
        || claim.contains("overage");
    if !overage {
        return false;
    }
    // A healthy utilization is a valid number in [0, 1).
    let healthy = |window: &str| {
        limit(&format!("{window}-utilization"))
            .and_then(|text| text.trim().parse::<f64>().ok())
            .is_some_and(|value| (0.0..1.0).contains(&value))
    };
    let has = |window: &str| limit(&format!("{window}-utilization")).is_some();
    let absent_or_healthy = |window: &str| !has(window) || healthy(window);
    (allowed(five) && allowed(seven))
        || (allowed(seven) && five.is_empty() && (healthy("5h") || (unified == "rejected" && !has("5h"))))
        || (allowed(five) && seven.is_empty() && healthy("7d"))
        || (unified == "rejected"
            && five.is_empty()
            && seven.is_empty()
            && claim.contains("overage")
            && absent_or_healthy("5h")
            && absent_or_healthy("7d"))
}

/// A unified rate-limit status that lets requests through.
fn allowed(status: &str) -> bool {
    matches!(status, "allowed" | "allowed_warning")
}

fn path(operation: Operation) -> Result<&'static str> {
    match operation {
        Operation::Generate => Ok("/v1/messages"),
        Operation::CountTokens => Ok("/v1/messages/count_tokens"),
        _ => Err(Error::InvalidRequest("this operation is not supported by Anthropic".into())),
    }
}

/// What both Anthropic providers do to a Messages body first: set the model and streaming, leave out what the
/// model refuses in a translated request, drop thinking that another provider made or a disabled setting left behind,
/// and refuse what Anthropic would reject. Returns whether the caller placed cache breakpoints of its own.
/// `inline_tools` says whether the request goes out as Claude Code, whose betas let a tool be declared mid-conversation.
fn messages_body(
    body: &mut Value,
    model: &str,
    operation: Operation,
    stream: bool,
    translated: bool,
    inline_tools: bool,
) -> Result<bool> {
    let count_tokens = operation == Operation::CountTokens;
    // Reference: CLIProxyAPI ffbb016c. Whitespace and already empty turns belong to the caller.
    if let Some(messages) = body["messages"].as_array_mut() {
        messages.retain_mut(|message| {
            let assistant = message["role"] == "assistant";
            let Some(parts) = message["content"].as_array_mut() else { return true };
            let was_empty = parts.is_empty();
            parts.retain(|part| part["type"] != "text" || part["text"] != "");
            !assistant || was_empty || !parts.is_empty()
        });
    }
    let explicit_cache = has_claude_cache_control(body);
    body["model"] = model.into();
    if let Some(object) = body.as_object_mut() {
        if count_tokens {
            object.shift_remove("stream");
            object.shift_remove("max_tokens");
        } else {
            object.insert("stream".into(), stream.into());
        }
    }
    if translated {
        policy::translated(body, model);
        // Token counting takes no system turns.
        if !inline_tools || count_tokens || !family::inline_tools(model) {
            policy::tool_additions_in_tools(body);
        }
    }
    if !count_tokens {
        policy::forced_tools(body, model);
    }
    policy::web_search_domains(body);
    policy::advisor_models(body);
    policy::tool_property_names(body);
    strip_foreign_thinking(body);
    // Reference: CLIProxyAPI 0a50e349. Both 5.6 models accept only adaptive thinking.
    if family::claude_5_6(model) {
        match body["thinking"]["type"].as_str() {
            Some("disabled" | "between_tools") => crate::thinking::disable_claude_thinking(body, &[]),
            Some("enabled") => {
                body["thinking"]["type"] = "adaptive".into();
                if let Some(thinking) = body["thinking"].as_object_mut() {
                    thinking.remove("budget_tokens");
                }
            }
            _ => {}
        }
    } else {
        crate::thinking::normalize_disabled_claude(body, model, family::sonnet_5_5(model));
    }
    policy::validate_messages(body, count_tokens)?;
    Ok(explicit_cache)
}

/// The key the client called proxi with, which keeps one caller's tool aliases the same on every account. Reference:
/// CLIProxyAPI resolveClaudeMCPAliasOptions.
fn client_key(headers: &HeaderMap) -> &str {
    let raw = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    raw("authorization")
        .and_then(|value| value.strip_prefix("Bearer ").or(value.strip_prefix("bearer ")))
        .or_else(|| raw("x-api-key"))
        .filter(|key| !key.trim().is_empty())
        .unwrap_or("proxi-claude-mcp-default-caller")
}

/// Both providers only reach api.anthropic.com, so unlike CLIProxyAPI, which leaves custom base URLs such as Kimi
/// uncompressed, proxi needs no host check.
fn compress(config: &crate::config::Config, body: &[u8]) -> Option<(&'static str, Vec<u8>)> {
    if !config.claude.compress_requests {
        return None;
    }
    compression::gzip(body).map(|body| ("gzip", body))
}

/// Anthropic API key. Requests go to the Messages API without Claude Code identity or subscription betas.
pub struct AnthropicApi {
    base_url: String,
}

impl Default for AnthropicApi {
    fn default() -> Self {
        Self::with_endpoint("https://api.anthropic.com")
    }
}

impl AnthropicApi {
    pub fn with_endpoint(base_url: impl Into<String>) -> Self {
        Self { base_url: base_url.into().trim_end_matches('/').into() }
    }
}

impl Provider for AnthropicApi {
    fn id(&self) -> &'static str {
        "anthropic-api"
    }
    fn label(&self) -> &'static str {
        "Anthropic"
    }
    fn kind(&self) -> super::Kind {
        super::Kind::ApiKey
    }
    fn format(&self) -> Upstream {
        Upstream::Claude
    }
    fn accepts_model(&self, model: &str) -> bool {
        model.starts_with("claude-")
    }
    fn upstream_operation(&self, operation: Operation) -> Operation {
        upstream_operation(operation)
    }
    fn input(&self, source: Format, operation: Operation, body: &Value) -> Result<Option<Value>> {
        input(source, operation, body)
    }
    fn output(&self, operation: Operation, value: Value, model: &str, _body: &Value) -> Result<Value> {
        output(operation, value, model)
    }
    fn prepare(&self, request: Request<'_>, credentials: &Credentials) -> Result<PreparedRequest> {
        let path = path(request.operation)?;
        let mut body = request.body;
        let explicit_cache =
            messages_body(&mut body, request.model, request.operation, request.stream, !request.native, false)?;
        if request.operation != Operation::CountTokens && !explicit_cache {
            policy::default_breakpoints(&mut body);
        }
        policy::cache_limits(&mut body, !explicit_cache);
        // A failover from a subscription changes the prefix an API key's thinking was signed under, too.
        bind_preserved_thinking(&mut body);
        let mut headers = HeaderMap::new();
        insert(&mut headers, "x-api-key", credentials.access_token.expose())?;
        insert(
            &mut headers,
            "anthropic-version",
            header(request.headers, "anthropic-version").unwrap_or("2023-06-01"),
        )?;
        insert(&mut headers, "content-type", "application/json")?;
        insert(&mut headers, "accept", if request.stream { "text/event-stream" } else { "application/json" })?;
        let betas = betas::api_betas(&mut body, request.headers, request.native);
        if !betas.is_empty() {
            insert(&mut headers, "anthropic-beta", &betas)?;
        }
        Ok(PreparedRequest { url: format!("{}{path}", self.base_url), headers, body, restore: None })
    }
    fn classify(&self, status: u16, headers: &HeaderMap, body: &Value) -> super::Failure {
        classify(status, headers, body)
    }
    fn repair(&self, status: u16, error: &Value, body: &Value) -> Option<Value> {
        without_foreign_thinking(status, error, body)
    }
    fn compress(&self, config: &crate::config::Config, body: &[u8]) -> Option<(&'static str, Vec<u8>)> {
        compress(config, body)
    }
    fn refused_encoding(&self, status: u16, error: &Value) -> bool {
        compression::refused(status, error)
    }
    fn list_models<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
    ) -> BoxFuture<'a, Result<Option<Vec<Value>>>> {
        Box::pin(async move {
            let models = list_models(|| {
                client
                    .get(format!("{}/v1/models", self.base_url))
                    .header("x-api-key", credentials.access_token.expose())
                    .header("anthropic-version", "2023-06-01")
                    .timeout(std::time::Duration::from_secs(20))
            })
            .await?;
            Ok(Some(models))
        })
    }
    fn import_credentials(&self, value: Value) -> Result<Credentials> {
        let credentials = super::import_api_key(&value, &["ANTHROPIC_API_KEY"])?;
        if credentials.access_token.expose().starts_with("sk-ant-oat") {
            return Err(Error::Authentication(
                "this is a Claude subscription token; sign in with anthropic-oauth instead".into(),
            ));
        }
        Ok(credentials)
    }
}

/// Reads every page of Anthropic's model list. `request` builds the request for one page.
async fn list_models(request: impl Fn() -> wreq::RequestBuilder) -> Result<Vec<Value>> {
    let mut models = Vec::new();
    let mut after: Option<String> = None;
    // Pages are bounded so a misbehaving endpoint cannot loop forever.
    for _ in 0..20 {
        let mut page = request().query(&[("limit", "1000")]);
        if let Some(after) = &after {
            page = page.query(&[("after_id", after)]);
        }
        let value = super::model_list(page.send().await.map_err(Error::Transport)?).await?;
        models.extend(value["data"].as_array().into_iter().flatten().filter_map(model_entry));
        match value["last_id"].as_str().filter(|last| !last.is_empty()) {
            Some(last) if value["has_more"] == true && after.as_deref() != Some(last) => after = Some(last.to_string()),
            _ => break,
        }
    }
    Ok(models)
}

/// A model entry from Anthropic's model list. Its capabilities describe the reasoning controls.
fn model_entry(model: &Value) -> Option<Value> {
    let id = model["id"].as_str()?;
    let created = model["created_at"]
        .as_str()
        .and_then(|date| chrono::DateTime::parse_from_rfc3339(date).ok())
        .map_or(0, |date| date.timestamp());
    let positive = |field: &str| model[field].as_u64().filter(|value| *value > 0);
    Some(json!({
        "id": id, "object": "model", "created": created, "owned_by": "anthropic",
        "display_name": model["display_name"], "context_length": positive("max_input_tokens"),
        "max_completion_tokens": positive("max_tokens"),
        "thinking": thinking_support(&model["capabilities"], positive("max_tokens")),
    }))
}

/// Capabilities in the shape of [`crate::thinking::Support`]. Null when the list gives no capabilities.
fn thinking_support(capabilities: &Value, max_tokens: Option<u64>) -> Value {
    let thinking = &capabilities["thinking"];
    if !thinking.is_object() {
        return Value::Null;
    }
    let supported = |value: &Value| value["supported"] == true;
    if !supported(thinking) {
        return false.into();
    }
    let effort = &capabilities["effort"];
    let levels = ["low", "medium", "high", "xhigh", "max"]
        .into_iter()
        .filter(|level| supported(effort) && supported(&effort[*level]))
        .collect::<Vec<_>>();
    let types = &thinking["types"];
    // A model without `disabled` may still turn thinking off with `between_tools`, as Sonnet 5.5 does.
    let between_tools = !supported(&types["disabled"]) && supported(&types["between_tools"]);
    let mut support = json!({
        "zero_allowed": supported(&types["disabled"]) || between_tools, "dynamic_allowed": supported(&types["adaptive"]),
        "levels": levels,
    });
    if between_tools {
        support["disable_type"] = "between_tools".into();
    }
    if supported(&types["enabled"]) {
        support["min"] = 1024.into();
        support["max"] = max_tokens.unwrap_or(128_000).into();
    }
    support
}

/// Newer models bind signed thinking blocks to the request prefix that produced them. Proxi can change that prefix:
/// cloaking, translation, compaction, or a failover to another account. With `drop_block`, Anthropic drops a block
/// whose prefix changed instead of rejecting the request. Reference: CLIProxyAPI applyClaudePreservedThinkingBinding.
fn bind_preserved_thinking(body: &mut Value) {
    let model = body["model"].as_str().unwrap_or_default();
    let forced = matches!(body["tool_choice"]["type"].as_str(), Some("any" | "tool"));
    if !family::preserved_thinking(model) || forced {
        return;
    }
    let thinking = &body["thinking"];
    if !thinking.is_null() {
        // Haiku 5.5 and Sonnet 5.5 take the binding only with adaptive thinking.
        let accepts = match thinking["type"].as_str().map(str::trim) {
            Some("adaptive") => true,
            Some("enabled") => !family::haiku_5_5(model) && !family::sonnet_5_5(model) && !family::claude_5_6(model),
            _ => false,
        };
        if !accepts || !thinking["block_binding"]["prefix_mismatch_behavior"].is_null() {
            return;
        }
    }
    let signed = body["messages"].as_array().into_iter().flatten().any(|message| {
        message["content"].as_array().into_iter().flatten().any(|block| {
            let present = |field: &str| block[field].as_str().is_some_and(|value| !value.trim().is_empty());
            (block["type"] == "thinking" && present("signature"))
                || (block["type"] == "redacted_thinking" && present("data"))
        })
    });
    if !signed {
        return;
    }
    // These models think adaptively when the request says nothing.
    if body["thinking"].is_null() {
        body["thinking"] = json!({ "type": "adaptive" });
    }
    body["thinking"]["block_binding"]["prefix_mismatch_behavior"] = "drop_block".into();
}

fn random_device_id() -> String {
    rand::random::<[u8; 32]>().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Thinking blocks that carried another provider's reasoning through a Claude
/// client would fail Anthropic's signature check. GPT's commentary is not reasoning, so it stays as text. Reference:
/// CLIProxyAPI 531721bf, RestoreCodexCommentaryMarkers.
fn strip_foreign_thinking(body: &mut Value) {
    for m in body["messages"].as_array_mut().into_iter().flatten() {
        if let Some(blocks) = m["content"].as_array_mut() {
            blocks.retain_mut(|b| {
                let signature = b["signature"].as_str().filter(|_| b["type"] == "thinking").unwrap_or_default();
                if signature.trim() == COMMENTARY_SIG {
                    let text = b["thinking"].as_str().unwrap_or_default();
                    let keep = !text.trim().is_empty();
                    if keep {
                        *b = json!({ "type": "text", "text": text });
                    }
                    keep
                } else {
                    !signature.starts_with("cpx-")
                }
            });
        }
    }
}

fn has_claude_cache_control(body: &Value) -> bool {
    !body["cache_control"].is_null()
        || ["tools", "system"]
            .iter()
            .any(|field| body[field].as_array().into_iter().flatten().any(|block| !block["cache_control"].is_null()))
        || body["messages"].as_array().into_iter().flatten().any(|message| {
            message["content"].as_array().into_iter().flatten().any(|block| !block["cache_control"].is_null())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_per_minute_limit_waits_for_its_retry_after_not_the_plan_reset() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "20".parse().unwrap());
        let later = (chrono::Utc::now() + chrono::Duration::hours(4)).to_rfc3339();
        headers.insert("anthropic-ratelimit-unified-reset", later.parse().unwrap());
        let body = |message: &str| json!({"type":"error","error":{"type":"rate_limit_error","message":message}});
        let per_minute = classify(
            429,
            &headers,
            &body("This request would exceed the output tokens per minute rate limit. Please try again later."),
        );
        assert!(per_minute.retry_after.unwrap() < std::time::Duration::from_secs(60));
        // Without a per-minute message, the plan reset still decides.
        let plan = classify(429, &headers, &body("rate limited"));
        assert!(plan.retry_after.unwrap() > std::time::Duration::from_secs(3 * 3600));
    }

    #[test]
    fn a_fast_mode_refusal_belongs_to_the_request_unless_the_plan_is_spent() {
        let body = json!({"type":"error","error":{"type":"rate_limit_error","message":"Usage credits are required for fast mode."}});
        let failure = classify(429, &HeaderMap::new(), &body);
        assert!(!failure.retryable);
        let mut headers = HeaderMap::new();
        headers.insert("anthropic-ratelimit-unified-5h-status", "rejected".parse().unwrap());
        let failure = classify(429, &headers, &body);
        assert!(failure.retryable);
        assert_eq!(failure.scope, super::super::Scope::Account);
    }
}
