//! OpenRouter keys, including keys issued by its browser PKCE flow, spend account credits.

use std::time::Duration;

use axum::http::HeaderMap;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::{Failure, Kind, Operation, PreparedRequest, Provider, Request, insert};
use crate::auth::Credentials;
use crate::auth::oauth::{self, Authorization, Encoding, OAuthConfig};
use crate::ir::Upstream;
use crate::{Error, Result};

pub struct OpenRouter {
    base_url: String,
    token_url: String,
}

impl Default for OpenRouter {
    fn default() -> Self {
        Self::with_endpoints("https://openrouter.ai/api/v1", "https://openrouter.ai/api/v1/auth/keys")
    }
}

impl OpenRouter {
    pub fn with_endpoints(base_url: impl Into<String>, token_url: impl Into<String>) -> Self {
        Self { base_url: base_url.into().trim_end_matches('/').into(), token_url: token_url.into() }
    }

    fn get(&self, client: &wreq::Client, credentials: &Credentials, path: &str) -> wreq::RequestBuilder {
        client
            .get(format!("{}{path}", self.base_url))
            .bearer_auth(credentials.access_token.expose())
            .header("accept", "application/json")
            .timeout(Duration::from_secs(20))
    }
}

impl Provider for OpenRouter {
    fn id(&self) -> &'static str {
        "openrouter"
    }
    fn label(&self) -> &'static str {
        "OpenRouter"
    }
    fn kind(&self) -> Kind {
        Kind::ApiKey
    }
    fn format(&self) -> Upstream {
        Upstream::Chat
    }
    fn accepts_model(&self, model: &str) -> bool {
        model.contains('/')
    }
    fn handles(&self, operation: Operation) -> bool {
        operation == Operation::Generate
    }

    fn prepare(&self, request: Request<'_>, credentials: &Credentials) -> Result<PreparedRequest> {
        if !self.handles(request.operation) {
            return Err(Error::InvalidRequest("OpenRouter supports chat generation only".into()));
        }
        let mut body = request.body;
        let object = body.as_object_mut().ok_or_else(|| Error::InvalidRequest("expected an object".into()))?;
        object.insert("model".into(), request.model.into());
        object.insert("stream".into(), request.stream.into());
        // Reference: OpenRouter reasoning tokens API uses reasoning.effort rather than reasoning_effort.
        if let Some(effort) = object.remove("reasoning_effort").filter(|effort| !effort.is_null()) {
            let reasoning = object.entry("reasoning").or_insert_with(|| json!({}));
            let reasoning =
                reasoning.as_object_mut().ok_or_else(|| Error::InvalidRequest("reasoning must be an object".into()))?;
            reasoning.entry("effort").or_insert(effort);
        }
        if request.stream {
            let options = object.entry("stream_options").or_insert_with(|| json!({}));
            let options = options
                .as_object_mut()
                .ok_or_else(|| Error::InvalidRequest("stream_options must be an object".into()))?;
            options.insert("include_usage".into(), true.into());
        }
        let mut headers = HeaderMap::new();
        insert(&mut headers, "authorization", &format!("Bearer {}", credentials.access_token.expose()))?;
        insert(&mut headers, "content-type", "application/json")?;
        insert(&mut headers, "accept", if request.stream { "text/event-stream" } else { "application/json" })?;
        Ok(PreparedRequest { url: format!("{}/chat/completions", self.base_url), headers, body, restore: None })
    }

    fn classify(&self, status: u16, headers: &HeaderMap, body: &Value) -> Failure {
        // Reference: CLIProxyAPI 9717e325 OpenAICompatExecutor openAICompatRetryAfter.
        // OpenRouter also uses Retry-After for 402 in-flight budgets and 503 unavailable providers.
        let mut failure = Failure::from_status(status, headers);
        if status == 429 && failure.retry_after.is_none() {
            let code = body["error"]["code"].as_str().unwrap_or_default().to_ascii_lowercase();
            let message = super::error_message(body).unwrap_or_default().to_ascii_lowercase();
            if code.contains("tpmratelimitexceeded")
                || (message.contains("tokens per minute") && message.contains("limit") && message.contains("exceeded"))
            {
                failure.retry_after = Some(Duration::from_secs(60));
            }
        }
        // Reference: OpenRouter errors-and-debugging, moderation and guardrail errors are request refusals.
        if status == 403
            && (body["error"]["metadata"]["reasons"].is_array()
                || body["error"]["metadata"]["patterns"].is_array()
                || body["error"]["metadata"]["error_type"] == "content_policy_violation")
        {
            return Failure::request(status);
        }
        failure
    }

    fn list_models<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
    ) -> BoxFuture<'a, Result<Option<Vec<Value>>>> {
        Box::pin(async move {
            // Reference: OpenRouter GET /api/v1/models/user, also used by Pi's personalized catalog.
            let response = self.get(client, credentials, "/models/user").send().await.map_err(Error::Transport)?;
            let value = super::model_list(response).await?;
            let models = value["data"].as_array().expect("validated model list").iter().filter_map(|model| {
                let id = model["id"].as_str().filter(|id| !id.is_empty())?;
                let architecture = &model["architecture"];
                if !architecture["output_modalities"].as_array()?.iter().any(|modality| modality == "text") {
                    return None;
                }
                let mut entry = json!({"id":id, "display_name":model["name"],
                    "context_length":model["top_provider"]["context_length"].as_u64().or_else(|| model["context_length"].as_u64()),
                    "max_completion_tokens":model["top_provider"]["max_completion_tokens"],
                    "input_modalities":architecture["input_modalities"], "output_modalities":architecture["output_modalities"],
                    "supported_parameters":model["supported_parameters"], "pricing":model["pricing"]});
                if let Some(parameters) = model["supported_parameters"].as_array() {
                    entry["thinking"] = parameters.iter().any(|parameter| matches!(parameter.as_str(), Some("reasoning" | "reasoning_effort" | "include_reasoning"))).into();
                }
                // Reference: OpenRouter reasoning tokens API, "Discovering per-model reasoning options".
                if let Some(efforts) = model["reasoning"].get("supported_efforts") {
                    let levels = if efforts.is_null() {
                        vec!["minimal", "low", "medium", "high", "xhigh", "max"]
                    } else {
                        efforts.as_array().into_iter().flatten().filter_map(|effort|
                            effort.as_str().and_then(crate::thinking::Level::parse).map(crate::thinking::Level::as_str)
                        ).collect::<Vec<_>>()
                    };
                    if !levels.is_empty() {
                        entry["thinking"] = json!({"levels":levels,
                            "zero_allowed":model["reasoning"]["mandatory"] != true,"dynamic_allowed":true,
                            "budget_allowed":model["reasoning"]["supports_max_tokens"] == true});
                    }
                }
                Some(entry)
            }).collect();
            Ok(Some(models))
        })
    }

    fn check<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
    ) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            // Reference: OpenRouter GET /api/v1/key checks the key without generating billed output.
            let response = self.get(client, credentials, "/key").send().await.map_err(Error::Transport)?;
            let value = super::json(response).await?;
            if !value["data"].is_object() {
                return Err(Error::Upstream {
                    status: 502,
                    message: "key response has no data object".into(),
                    retry_after: None,
                });
            }
            Ok(vec!["API key accepted".into()])
        })
    }

    fn import_credentials(&self, value: Value) -> Result<Credentials> {
        if value.get("type").is_some() && !matches!(value["type"].as_str(), Some("api_key" | "openrouter")) {
            return Err(Error::Authentication("credential file is not an OpenRouter API key".into()));
        }
        super::import_api_key(&value, &["OPENROUTER_API_KEY"])
    }

    fn oauth(&self) -> Option<OAuthConfig> {
        // Reference: https://openrouter.ai/docs/guides/overview/auth/oauth
        Some(OAuthConfig {
            authorize_url: "https://openrouter.ai/auth",
            token_url: self.token_url.clone(),
            client_id: String::new(),
            redirect_uri: "http://127.0.0.1:7767/oauth/callback",
            redirect_parameter: "callback_url",
            scope: "",
            refresh_scope: None,
            resource: None,
            encoding: Encoding::Json,
            token_state: false,
            extra_authorize: vec![("key_label".into(), "proxi".into())],
        })
    }

    fn exchange<'a>(
        &'a self,
        client: &'a wreq::Client,
        authorization: &'a Authorization,
        verifier: &'a str,
        _state: &'a str,
    ) -> BoxFuture<'a, Result<Credentials>> {
        Box::pin(async move {
            // Reference: OpenRouter OAuth PKCE exchange returns a permanent key, not a refreshable token.
            let response = client
                .post(&self.token_url)
                .header("accept", "application/json")
                .json(&json!({"code":authorization.code, "code_verifier":verifier, "code_challenge_method":"S256"}))
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .map_err(Error::Transport)?;
            let status = response.status().as_u16();
            if !(200..300).contains(&status) {
                return Err(Error::Authentication(format!("OpenRouter key exchange returned HTTP {status}")));
            }
            let body = oauth::read_body(response, 64 * 1024)
                .await
                .map_err(|_| Error::Authentication("OpenRouter key exchange response could not be read".into()))?;
            let value: Value = serde_json::from_slice(&body)
                .map_err(|_| Error::Authentication("OpenRouter key exchange returned invalid JSON".into()))?;
            let key = value["key"]
                .as_str()
                .ok_or_else(|| Error::Authentication("OpenRouter key exchange returned no key".into()))?;
            Credentials::api_key(key)
        })
    }
}
