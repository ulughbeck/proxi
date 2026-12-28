//! Sign in with ChatGPT: OpenAI's sanctioned way for local and open-source apps to spend a ChatGPT plan on the public
//! API. proxi registers as its own OAuth client, so the login shares nothing with Codex's, and requests go to the
//! public Responses API without any client's identity. References: OpenAI's Sign in with ChatGPT DevKit
//! (packages/local/src), developers.openai.com/siwc, and CLIProxyAPI siwc_auth.go.

use std::time::Duration;

use axum::http::HeaderMap;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::super::{Failure, Operation, PreparedRequest, Provider, Request, Scope, header, insert};
use crate::auth::oauth::{self, Authorization, Encoding, OAuthConfig};
use crate::auth::{Credentials, parse_tokens};
use crate::ir::{Format, Upstream};
use crate::{Error, Result};

/// The client an authorization names before registration. The callback carries the client issued in its place.
const REGISTRATION_CLIENT: &str = "dynamic_agent_client";
/// The scope that lets the tokens spend the plan. Identity scopes alone sign in without it.
const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";

pub struct OpenAiSiwc {
    base_url: String,
    token_url: String,
}

impl Default for OpenAiSiwc {
    fn default() -> Self {
        Self::with_endpoints("https://api.openai.com/v1", "https://auth.openai.com/api/accounts/oauth/token")
    }
}

impl OpenAiSiwc {
    /// Explicit endpoint injection supports local contract tests.
    pub fn with_endpoints(base_url: impl Into<String>, token_url: impl Into<String>) -> Self {
        Self { base_url: base_url.into().trim_end_matches('/').into(), token_url: token_url.into() }
    }

    /// The OAuth settings with the client this account was issued in place of the registration client.
    fn issued(&self, client_id: &str) -> OAuthConfig {
        let mut config = self.oauth().expect("subscription OAuth config");
        config.client_id = client_id.into();
        config
    }
}

/// A grant that leaves out the plan scope signs proxi in without letting it spend the plan, as when the user turns
/// plan usage off. A refresh may leave the scope out when it is unchanged.
fn plan_granted(tokens: &Value) -> Result<()> {
    match tokens["scope"].as_str() {
        Some(scope) if !scope.split_whitespace().any(|scope| scope == PLAN_SCOPE) => Err(Error::Authentication(
            "ChatGPT did not let proxi use this plan; sign in again and allow plan usage".into(),
        )),
        _ => Ok(()),
    }
}

/// The error code of a Responses error, an OAuth error, or an error event. Earlier responses name the same errors
/// with `_v2`.
fn error_code(body: &Value) -> Option<String> {
    let error = if body["error"].is_object() { &body["error"] } else { body };
    let code = error["code"].as_str().or_else(|| body["error"].as_str())?;
    Some(code.replace("subscription_sharing_v2_", "subscription_sharing_"))
}

/// Reference: DevKit errors.ts and the errors-and-recovery guide.
fn classify(status: u16, headers: &HeaderMap, body: &Value) -> Failure {
    match error_code(body).as_deref() {
        Some("subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable") => {
            Failure::account(503, None)
        }
        // This account or workspace cannot share its plan. Signing in again does not change that.
        Some(
            "subscription_sharing_user_not_eligible"
            | "subscription_sharing_invalid_user"
            | "subscription_sharing_client_not_enabled"
            | "chatpass_v2_scope_not_authorized"
            | "chatpass_v2_invalid_authorization_context",
        ) => Failure::account(403, Some(Duration::from_secs(3600))),
        // Plan usage serves less of the API than an API key or the Codex backend, which can still take this request.
        // The refusal is about the request, so nothing rests.
        Some("subscription_sharing_unsupported_capability" | "subscription_sharing_route_not_supported") => Failure {
            status,
            retryable: true,
            scope: Scope::Model,
            retry_after: Some(Duration::ZERO),
            plan_limit: Vec::new(),
        },
        // A spent sharing allowance, or the limit the user set for proxi, is read as a spent Codex plan is: until the
        // reset time the error names, or half an hour, since OpenAI asks apps not to guess one.
        _ => super::classify(status, headers, body),
    }
}

/// A model entry from the account's model list. Only `list` models are meant for pickers.
fn entry(model: &Value) -> Option<Value> {
    let id = model["slug"].as_str().filter(|_| model["visibility"] == "list")?;
    Some(json!({"id":id,"object":"model","owned_by":"openai","display_name":model["display_name"]}))
}

impl Provider for OpenAiSiwc {
    fn id(&self) -> &'static str {
        "openai-siwc"
    }
    fn label(&self) -> &'static str {
        "OpenAI (Sign in with ChatGPT)"
    }
    fn format(&self) -> Upstream {
        Upstream::Responses
    }
    fn accepts_model(&self, model: &str) -> bool {
        super::accepts_model(model)
    }
    /// Plan usage has no search endpoint, so Codex's web search goes to another account.
    fn handles(&self, operation: Operation) -> bool {
        operation != Operation::Search
    }
    /// Plan usage answers only streamed requests.
    fn requires_stream(&self, operation: Operation, _model: &str) -> bool {
        operation == Operation::Generate
    }
    /// Plan usage serves no compaction endpoint, so a compaction is an ordinary request for a summary, as for Claude.
    fn upstream_operation(&self, operation: Operation) -> Operation {
        if operation == Operation::Compact { Operation::Generate } else { operation }
    }
    fn input(&self, source: Format, operation: Operation, body: &Value) -> Result<Option<Value>> {
        if source != Format::Responses {
            return Ok(None);
        }
        let mut body = body.clone();
        if operation == Operation::Compact {
            return crate::compaction::summary(body).map(Some);
        }
        // A summary this provider made earlier comes back as a capsule the upstream cannot read.
        crate::compaction::expand(&mut body)?;
        // Plan usage refuses Codex subagent tasks with subscription_sharing_unsupported_capability, which fails the
        // parent turn too. Reference: CLIProxyAPI issue #6833.
        crate::formats::agent_messages(&mut body);
        Ok(Some(body))
    }
    fn output(&self, operation: Operation, value: Value, model: &str, _body: &Value) -> Result<Value> {
        if operation == Operation::Compact { crate::compaction::finish(value, model) } else { Ok(value) }
    }
    fn local_response(&self, operation: Operation, body: &Value, model: &str) -> Result<Option<Value>> {
        super::local_count(operation, body, model)
    }

    /// Plan usage requires `store: false` and a stream, and rejects system messages and several sampling fields.
    /// Reference: the models-and-inference guide and CLIProxyAPI stripCodexSIWCUnsupportedFields.
    fn prepare(&self, request: Request<'_>, credentials: &Credentials) -> Result<PreparedRequest> {
        if request.operation != Operation::Generate {
            return Err(Error::InvalidRequest("Sign in with ChatGPT serves only Responses generation".into()));
        }
        let mut body = request.body;
        body["model"] = request.model.into();
        let object = body.as_object_mut().expect("validated body");
        object.insert("store".into(), false.into());
        object.insert("stream".into(), true.into());
        for key in [
            "max_completion_tokens",
            "temperature",
            "prompt_cache_retention",
            "prompt_cache_options",
            "previous_response_id",
            "safety_identifier",
            "stream_options",
            "background",
            "generate",
        ] {
            object.remove(key);
        }
        // Responses rejects limits under 16, and a native Responses body does not pass through the format's clamp.
        // Reference: CLIProxyAPI 01b24f1f and bfac8586 forward max_output_tokens to Codex OAuth and SIWC.
        if let Some(limit) = object.get_mut("max_output_tokens").filter(|limit| limit.as_u64().is_some_and(|n| n < 16))
        {
            *limit = 16.into();
        }
        if object.get("instructions").and_then(Value::as_str).is_some_and(|text| text.trim().is_empty()) {
            object.remove("instructions");
        }
        super::input_items(&mut body);
        super::inline_audio(&mut body);
        // Each effort is fitted to the model before the updates collapse into one.
        super::clamp_efforts(&mut body, request.model);
        // Plan usage rejects Codex's per-turn configuration_update items, so the last effort one sets becomes the
        // request's. Reference: CLIProxyAPI CollapseConfigurationUpdates.
        let effort = body["input"].as_array().into_iter().flatten().rev().find_map(|item| {
            (item["type"] == "configuration_update")
                .then(|| item["reasoning"]["effort"].as_str().map(str::trim).filter(|effort| !effort.is_empty()))
                .flatten()
                .map(str::to_lowercase)
        });
        if let Some(effort) = effort {
            if !body["reasoning"].is_object() {
                body["reasoning"] = json!({});
            }
            body["reasoning"]["effort"] = effort.into();
        }
        if let Some(items) = body["input"].as_array_mut() {
            items.retain(|item| {
                item["type"] != "compaction_trigger"
                    && item["type"] != "configuration_update"
                    && !super::wrapped_reasoning(item)
            });
            for item in items {
                if let Some(object) = item.as_object_mut()
                    && object.get("role").is_some_and(|role| role == "system")
                {
                    object.insert("role".into(), "developer".into());
                }
                super::unstored(item);
            }
        }
        super::schema::clean_body_tools(&mut body);
        let mut headers = HeaderMap::new();
        insert(&mut headers, "authorization", &format!("Bearer {}", credentials.access_token.expose()))?;
        insert(&mut headers, "user-agent", concat!("proxi/", env!("CARGO_PKG_VERSION")))?;
        insert(&mut headers, "content-type", "application/json")?;
        insert(&mut headers, "accept", "text/event-stream")?;
        // An organization or project would name a Platform account, which these tokens are not.
        if let Some(value) = header(request.headers, "x-client-request-id") {
            insert(&mut headers, "x-client-request-id", value)?;
        }
        Ok(PreparedRequest { url: format!("{}/responses", self.base_url), headers, body, restore: None })
    }

    fn fit_images(&self, body: &mut Value, sent: &Value, setting: crate::config::ImageGeneration) {
        super::fit_images(body, sent, setting);
    }
    fn classify(&self, status: u16, headers: &HeaderMap, body: &Value) -> Failure {
        classify(status, headers, body)
    }
    fn repair(&self, status: u16, error: &Value, body: &Value) -> Option<Value> {
        super::without_foreign_reasoning(status, error, body)
            .or_else(|| super::without_reasoning(status, error, body))
            .or_else(|| super::without_sampling(status, error, body))
    }

    /// The models this account's plan serves, which differ from an API key's list in shape.
    fn list_models<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
    ) -> BoxFuture<'a, Result<Option<Vec<Value>>>> {
        Box::pin(async move {
            let response = client
                .get(format!("{}/models", self.base_url))
                .bearer_auth(credentials.access_token.expose())
                .header("accept", "application/json")
                .timeout(Duration::from_secs(20))
                .send()
                .await
                .map_err(Error::Transport)?;
            let value = super::super::json(response).await?;
            let models = value["models"].as_array().ok_or_else(|| Error::Upstream {
                status: 502,
                message: "Sign in with ChatGPT model list has no models array".into(),
                retry_after: None,
            })?;
            Ok(Some(models.iter().filter_map(entry).collect()))
        })
    }

    /// Plan usage reports no usage to apps: ChatGPT's usage service refuses these tokens, and OpenAI points users to
    /// the settings page instead. Reference: the errors-and-recovery guide.
    fn check<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
    ) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let count = self.list_models(client, credentials).await?.map_or(0, |models| models.len());
            let identity = super::super::signed_in(credentials.email.as_deref(), None);
            Ok(identity
                .into_iter()
                .chain([
                    format!("{count} models available"),
                    "usage is shown only at https://chatgpt.com/settings/usage".into(),
                ])
                .collect())
        })
    }

    /// A copy of another app's login would rotate the same refresh token as that app, so each one signs in itself.
    fn import_credentials(&self, _value: Value) -> Result<Credentials> {
        Err(Error::Authentication("Sign in with ChatGPT accounts are added with `proxi login openai-siwc`".into()))
    }

    fn oauth(&self) -> Option<OAuthConfig> {
        Some(OAuthConfig {
            authorize_url: "https://auth.openai.com/api/accounts/authorize",
            token_url: self.token_url.clone(),
            client_id: REGISTRATION_CLIENT.into(),
            redirect_uri: "http://127.0.0.1:1455/auth/callback",
            redirect_parameter: "redirect_uri",
            scope: "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
            refresh_scope: None,
            resource: Some("https://api.openai.com/v1"),
            encoding: Encoding::Form,
            token_state: false,
            extra_authorize: vec![
                // The app name the consent screen shows.
                ("agent_name_hint".into(), "proxi".into()),
                ("nonce".into(), uuid::Uuid::new_v4().simple().to_string()),
            ],
        })
    }

    /// An account that signs in again keeps the client its first sign-in was issued, rather than registering proxi
    /// once more. Reference: CLIProxyAPI 518b5cfe, GenerateSIWCReauthURL.
    fn oauth_again(&self, saved: &Credentials) -> Option<OAuthConfig> {
        let mut config = self.oauth()?;
        if let Some(client_id) = &saved.client_id {
            config.client_id = client_id.clone();
            config.extra_authorize.retain(|(name, _)| name != "agent_name_hint");
        }
        Some(config)
    }

    /// Access tokens last an hour. Refresh tokens rotate, so an idle account is not refreshed in the background.
    /// Reference: DevKit credentialsForRequest.
    fn refresh<'a>(
        &'a self,
        _client: &'a wreq::Client,
        credentials: &'a Credentials,
        _force: bool,
    ) -> BoxFuture<'a, Result<Credentials>> {
        Box::pin(async move {
            // The server's renewal window holds for a forced refresh too.
            // Reference: CLIProxyAPI 80ee739f, SIWCEarliestRefreshTime in codex_executor_auth.go.
            if credentials
                .issued
                .as_ref()
                .and_then(|issued| issued.earliest_refresh_at)
                .is_some_and(|at| at > chrono::Utc::now())
            {
                return Ok(credentials.clone());
            }
            let client_id = credentials
                .client_id
                .as_deref()
                .ok_or_else(|| Error::Authentication("this account has no issued client ID; sign in again".into()))?;
            let tokens = oauth::refresh_token(self.http_profile(), &self.issued(client_id), credentials).await?;
            plan_granted(&tokens)?;
            parse_tokens(&tokens, Some(credentials))
        })
    }

    fn exchange<'a>(
        &'a self,
        client: &'a wreq::Client,
        authorization: &'a Authorization,
        verifier: &'a str,
        state: &'a str,
    ) -> BoxFuture<'a, Result<Credentials>> {
        Box::pin(async move {
            let client_id = authorization
                .client_id
                .as_deref()
                .filter(|id| {
                    *id != REGISTRATION_CLIENT
                        && (1..=200).contains(&id.len())
                        && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                })
                .ok_or_else(|| {
                    Error::Authentication("ChatGPT did not finish registering proxi; sign in again".into())
                })?;
            let config = self.issued(client_id);
            let tokens = oauth::exchange_token(client, &config, &authorization.code, verifier, state).await?;
            plan_granted(&tokens)?;
            let mut credentials = parse_tokens(&tokens, None)?;
            credentials.client_id = Some(client_id.into());
            Ok(credentials)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_usage_errors_rest_the_account_or_pass_the_request_on() {
        let body = |code: &str| json!({"error":{"code":code,"message":"refused"}});
        let spent = classify(429, &HeaderMap::new(), &body("subscription_sharing_usage_limit_exceeded"));
        assert_eq!((spent.scope, spent.retry_after), (Scope::Account, Some(Duration::from_secs(1800))));
        let ineligible = classify(403, &HeaderMap::new(), &body("subscription_sharing_v2_user_not_eligible"));
        assert_eq!((ineligible.status, ineligible.scope), (403, Scope::Account));
        let unsupported = classify(400, &HeaderMap::new(), &body("subscription_sharing_unsupported_capability"));
        assert!(unsupported.retryable);
        assert_eq!((unsupported.scope, unsupported.retry_after), (Scope::Model, Some(Duration::ZERO)));
        assert!(!classify(400, &HeaderMap::new(), &body("invalid_request_error")).retryable);
    }
}
