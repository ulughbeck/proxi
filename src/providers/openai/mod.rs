//! OpenAI providers: the ChatGPT subscription through the Codex backend, and the API key. Reference: CLIProxyAPI
//! codex_executor_request.go.

use axum::http::HeaderMap;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::{Operation, PreparedRequest, Provider, Request, header, insert};
use crate::auth::oauth::{self, Encoding, OAuthConfig};
use crate::auth::{Credentials, Secret, claims, parse_tokens, string, timestamp};
use crate::config::ImageGeneration;
use crate::ir::{Format, Upstream};
use crate::thinking::Level;
use crate::{Error, Result};

mod collaboration;
mod persistent;
mod schema;
mod siwc;
mod tokens;
mod usage;

pub use siwc::OpenAiSiwc;

/// The Codex version proxi presents as. ChatGPT lists only the models this version may use. Reference: CLIProxyAPI
/// ffe3be24, where gpt-6.3-astra needs 0.177.0.
pub const CODEX_VERSION: &str = "0.177.1";

pub struct OpenAiOAuth {
    clock: persistent::Clock,
    base_url: String,
    token_url: String,
}

impl Default for OpenAiOAuth {
    fn default() -> Self {
        Self::with_endpoints("https://chatgpt.com/backend-api/codex", "https://auth.openai.com/oauth/token")
    }
}

impl OpenAiOAuth {
    /// Explicit endpoint injection supports local contract tests.
    pub fn with_endpoints(base_url: impl Into<String>, token_url: impl Into<String>) -> Self {
        Self {
            clock: persistent::Clock::default(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            token_url: token_url.into(),
        }
    }

    fn user_agent(&self) -> String {
        format!("codex-tui/{CODEX_VERSION} (Mac OS 26.5.2; arm64) iTerm.app/3.6.11 (codex-tui; {CODEX_VERSION})")
    }

    /// A ChatGPT backend request with the Codex client's identity.
    fn backend(
        &self,
        client: &wreq::Client,
        method: wreq::Method,
        url: String,
        credentials: &Credentials,
    ) -> wreq::RequestBuilder {
        let mut request = client
            .request(method, url)
            .bearer_auth(credentials.access_token.expose())
            .header("user-agent", self.user_agent())
            .header("originator", "codex-tui")
            .header("accept", "application/json")
            .timeout(std::time::Duration::from_secs(20));
        if let Some(account) = &credentials.account_id {
            request = request.header("chatgpt-account-id", account);
        }
        request
    }

    /// The usage service sits beside the Codex backend: `/backend-api/wham` next to `/backend-api/codex`.
    fn wham(&self, path: &str) -> String {
        format!("{}/wham/{path}", self.base_url.strip_suffix("/codex").unwrap_or(&self.base_url))
    }
}

/// Models whose native Codex route is Responses Lite even when the client sent no flag. The catalog marks them;
/// proxi has no catalog, so it knows the `gpt-6` family. Reference: CLIProxyAPI CodexModelUsesResponsesLite.
fn lite_model(model: &str) -> bool {
    let (name, _) = crate::thinking::split_suffix(model);
    let slug = name.trim().to_ascii_lowercase();
    slug.rsplit('/').next().is_some_and(|slug| slug.trim().starts_with("gpt-6"))
}

/// Whether the request sets a reasoning effort: the field, a model suffix, or a `configuration_update` item.
/// Reference: CLIProxyAPI CodexRequestHasReasoningForHostedImageDoc.
fn requests_reasoning(body: &Value, model: &str) -> bool {
    let set = |value: &Value| value.as_str().is_some_and(|text| !text.trim().is_empty());
    crate::thinking::split_suffix(model).1.is_some()
        || (body["reasoning"].is_object() && set(&body["reasoning"]["effort"]))
        || set(&body["reasoning"])
        || body["input"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|item| item["type"] == "configuration_update" && set(&item["reasoning"]["effort"]))
}

/// Fits each reasoning effort a native request carries to the levels its model has, which a model-name suffix
/// already gets. The top-level effort and every `configuration_update` item are checked on their own, so an update
/// keeps its place in the timeline. A model no list describes, or an effort that is no level name, passes unchanged.
/// Reference: CLIProxyAPI f03f4cd8, normalizeNativeResponsesEffortDoc.
fn clamp_efforts(body: &mut Value, model: &str) {
    let fit = |effort: &mut Value| {
        let fitted = effort
            .as_str()
            .and_then(crate::thinking::Thinking::from_effort)
            .and_then(|thinking| crate::thinking::resolve(Upstream::Responses, thinking, model))
            .and_then(crate::thinking::Thinking::effort);
        if let Some(fitted) = fitted.filter(|fitted| effort.as_str() != Some(fitted)) {
            *effort = fitted.into();
        }
    };
    if let Some(effort) = body.get_mut("reasoning").and_then(|reasoning| reasoning.get_mut("effort")) {
        fit(effort);
    }
    for item in body["input"].as_array_mut().into_iter().flatten() {
        if item["type"] == "configuration_update"
            && let Some(effort) = item.get_mut("reasoning").and_then(|reasoning| reasoning.get_mut("effort"))
        {
            fit(effort);
        }
    }
}

/// Adds Codex's image tool for paid plans. Responses Lite and a Lite model with a reasoning effort get none, because
/// the hosted image model refuses the tool there; a standard request without reasoning gets it. Reference:
/// CLIProxyAPI 714f0526, ensureImageGenerationToolDoc in codex_executor_request.go.
fn image_tool(body: &mut Value, lite: bool, model: &str, credentials: &Credentials) {
    // Codex sends a compaction turn with no tools, so the summary covers the conversation and calls nothing.
    let compacting = crate::compaction::triggered(body);
    let blocked = lite || (lite_model(model) && requests_reasoning(body, model));
    if !blocked && !compacting && !model.ends_with("spark") && plan_type(credentials).as_deref() != Some("free") {
        let has_image = body["tools"].as_array().into_iter().flatten().any(crate::formats::responses::image_tool);
        if !has_image {
            if !body["tools"].is_array() {
                body["tools"] = json!([]);
            }
            body["tools"]
                .as_array_mut()
                .expect("tools array")
                .push(json!({"type":"image_generation","output_format":"png"}));
        }
    }
}

/// Fits a prepared request to the account's image generation setting: `client` keeps an image tool only when the
/// client sent one, and `off` keeps none, whether in `tools`, an `additional_tools` item, or `tool_choice`. Reference:
/// CLIProxyAPI a44702ef, shouldStripImageGeneration and removeToolTypeFromAdditionalToolsInputDoc.
fn fit_images(body: &mut Value, sent: &Value, setting: ImageGeneration) {
    let strip = match setting {
        ImageGeneration::Auto => false,
        ImageGeneration::Client => !crate::formats::responses::requests_images(sent),
        ImageGeneration::Off => true,
    };
    if !strip {
        return;
    }
    let image_tool = crate::formats::responses::image_tool;
    if let Some(tools) = body["tools"].as_array_mut() {
        tools.retain(|tool| !image_tool(tool));
    }
    if let Some(items) = body["input"].as_array_mut() {
        for item in items.iter_mut().filter(|item| item["type"] == "additional_tools") {
            if let Some(tools) = item["tools"].as_array_mut() {
                tools.retain(|tool| !image_tool(tool));
            }
        }
        items.retain(|item| {
            item["type"] != "additional_tools" || item["tools"].as_array().is_none_or(|t| !t.is_empty())
        });
    }
    let choice = &mut body["tool_choice"];
    let allowed = choice["type"] == "allowed_tools";
    if allowed && let Some(tools) = choice["tools"].as_array_mut() {
        tools.retain(|tool| !image_tool(tool));
    }
    let unusable =
        choice["type"] == "image_generation" || (allowed && choice["tools"].as_array().is_some_and(Vec::is_empty));
    if unusable && let Some(object) = body.as_object_mut() {
        object.remove("tool_choice");
    }
}

/// The hosted image model behind Codex's tool refuses `complexity`. Reference: CLIProxyAPI 8fb60326,
/// normalizeCodexImageGenerationToolsDoc.
fn strip_image_complexity(body: &mut Value) {
    let strip = |tools: &mut Value| {
        for tool in tools.as_array_mut().into_iter().flatten().filter(|tool| tool["type"] == "image_generation") {
            if let Some(tool) = tool.as_object_mut() {
                tool.remove("complexity");
            }
        }
    };
    strip(&mut body["tools"]);
    for item in body["input"].as_array_mut().into_iter().flatten().filter(|item| item["type"] == "additional_tools") {
        strip(&mut item["tools"]);
    }
}

/// One tool call at a time on Responses Lite, which the backend requires. Lite carries its tools in an input item, so
/// an empty `tools` there must keep the `false`. Over HTTP, a request without tools sends no `parallel_tool_calls`;
/// over a WebSocket it is left as the client sent it. Reference: CLIProxyAPI normalizeCodexParallelToolCalls and
/// normalizeCodexWebsocketParallelToolCalls.
fn parallel_tool_calls(body: &mut Value, lite: bool, websocket: bool) {
    if lite {
        body["parallel_tool_calls"] = false.into();
    } else if !websocket && body["tools"].as_array().is_none_or(Vec::is_empty) {
        body.as_object_mut().expect("validated body").remove("parallel_tool_calls");
    }
}

/// The ChatGPT plan the access token names, such as `free` or `pro`.
fn plan_type(credentials: &Credentials) -> Option<String> {
    claims(credentials.access_token.expose())["https://api.openai.com/auth"]["chatgpt_plan_type"]
        .as_str()
        .map(String::from)
}

/// No OpenAI upstream counts tokens for these accounts, so the count is estimated here.
fn local_count(operation: Operation, body: &Value, model: &str) -> Result<Option<Value>> {
    Ok((operation == Operation::CountTokens).then(|| json!({"input_tokens": tokens::count(body, model)})))
}

/// Reasoning proxi carried over from another provider's thinking, under a `cpx-` prefix. No OpenAI upstream can read
/// it.
fn wrapped_reasoning(item: &Value) -> bool {
    item["type"] == "reasoning" && item["encrypted_content"].as_str().is_some_and(|value| value.starts_with("cpx-"))
}

/// A string input as the one user message it stands for, so its items can be edited like any other.
fn input_items(body: &mut Value) {
    if let Some(text) = body["input"].as_str() {
        body["input"] = json!([{"type":"message", "role":"user", "content":[{"type":"input_text", "text":text}]}]);
    }
}

/// An upstream that stores nothing does not have the items IDs refer to, and `status` is output-only.
fn unstored(item: &mut Value) {
    if item["type"] != "item_reference"
        && let Some(object) = item.as_object_mut()
    {
        object.remove("id");
        object.remove("status");
    }
}

/// A Responses Lite request, by the header or, over WebSocket, the metadata copy of it. Only the flag counts, not an
/// `additional_tools` input item: the backend picks Lite by the flag proxi forwards, and Codex keeps those items in
/// its history, so a session that switches to a full Responses model still sends them. Reference: Codex
/// add_responses_lite_header, CLIProxyAPI IsCodexResponsesLiteRequest.
fn responses_lite(headers: &HeaderMap, body: &Value) -> bool {
    let truthy = |value: &str| value.trim().eq_ignore_ascii_case("true") || value.trim() == "1";
    let metadata = &body["client_metadata"]["ws_request_header_x_openai_internal_codex_responses_lite"];
    header(headers, "x-openai-internal-codex-responses-lite").is_some_and(truthy)
        || metadata == true
        || metadata.as_str().is_some_and(truthy)
}

/// Replayed `web_search_call` items need a declared web search tool, or the Codex backend fails with "response
/// protection is unavailable". Lite requests have no hosted tools, so the items are dropped instead. Reference:
/// CLIProxyAPI ensureWebSearchToolForHistory.
fn reconcile_web_search(body: &mut Value, lite: bool) {
    let replayed =
        body["input"].as_array().is_some_and(|items| items.iter().any(|item| item["type"] == "web_search_call"));
    let declared = body["tools"].as_array().into_iter().flatten().any(|tool| {
        matches!(tool["type"].as_str(), Some("web_search" | "web_search_preview" | "web_search_preview_2025_03_11"))
    });
    if !replayed || declared {
        return;
    }
    if lite {
        if let Some(items) = body["input"].as_array_mut() {
            items.retain(|item| item["type"] != "web_search_call");
        }
    } else {
        if !body["tools"].is_array() {
            body["tools"] = json!([]);
        }
        body["tools"].as_array_mut().expect("tools array").push(json!({ "type": "web_search" }));
    }
}

impl Provider for OpenAiOAuth {
    fn id(&self) -> &'static str {
        "openai-oauth"
    }
    fn quota_source(&self) -> Option<crate::usage::QuotaSource> {
        Some(crate::usage::QuotaSource::Codex)
    }
    fn client_version(&self) -> Option<String> {
        Some(CODEX_VERSION.into())
    }
    fn label(&self) -> &'static str {
        "OpenAI (ChatGPT Plus/Pro)"
    }
    fn http_profile(&self) -> crate::transport::Profile {
        crate::transport::Profile::Chrome
    }
    fn format(&self) -> Upstream {
        Upstream::Responses
    }
    fn accepts_model(&self, model: &str) -> bool {
        accepts_model(model)
    }
    fn supports_websocket(&self) -> bool {
        true
    }
    fn requires_stream(&self, operation: Operation, _model: &str) -> bool {
        matches!(operation, Operation::Generate | Operation::WebSocket)
    }
    /// Codex sends its compaction trigger in an ordinary turn, and the Codex backend answers it there, as it does
    /// over a WebSocket. Reference: CLIProxyAPI, whose Codex executor forwards the trigger unchanged.
    fn compacts_inline(&self) -> bool {
        true
    }
    fn input(&self, source: Format, _operation: Operation, body: &Value) -> Result<Option<Value>> {
        // Reference: CLIProxyAPI 19e651fa. Do not send the text alone when the user also supplied video.
        if source == Format::Chat
            && body["messages"].as_array().into_iter().flatten().any(|message| {
                message["role"] == "user"
                    && message["content"].as_array().into_iter().flatten().any(|part| part["type"] == "video_url")
            })
        {
            return Err(Error::InvalidRequest("Codex does not support video_url content".into()));
        }
        Ok(None)
    }
    fn local_response(&self, operation: Operation, body: &Value, model: &str) -> Result<Option<Value>> {
        if operation != Operation::CountTokens {
            return Ok(None);
        }
        let mut body = body.clone();
        self.clock.apply(&mut body, model, operation, &HeaderMap::new(), None)?;
        local_count(operation, &body, model)
    }
    fn prepare(&self, request: Request<'_>, credentials: &Credentials) -> Result<PreparedRequest> {
        let mut body = request.body;
        body["model"] = request.model.into();
        let path = match request.operation {
            Operation::Generate | Operation::WebSocket => "/responses",
            Operation::Search => "/alpha/search",
            Operation::Compact => "/responses/compact",
            Operation::CountTokens => {
                return Err(Error::InvalidRequest("ChatGPT does not expose an exact token-count API".into()));
            }
        };
        crate::compaction::expand_own(&mut body)?;
        let mut restore = None;
        if matches!(request.operation, Operation::Generate | Operation::WebSocket | Operation::Compact) {
            backend_compatible(&mut body);
            inline_audio(&mut body);
            clamp_efforts(&mut body, request.model);
            if request.native {
                let remember = self.clock.apply(
                    &mut body,
                    request.model,
                    request.operation,
                    request.headers,
                    request.client_session.then_some(request.session_id),
                )?;
                restore = if crate::gateway::codex_client(request.headers) && collaboration::rename(&mut body) {
                    Some(std::sync::Arc::new(move |event: &mut Value| {
                        if let Some(remember) = &remember {
                            remember(event);
                        }
                        collaboration::restore(event)
                    }) as super::Restore)
                } else {
                    remember
                };
            }
            if let Some(items) = body["input"].as_array_mut() {
                crate::formats::responses::sanitize_orphan_outputs(items);
            }
        }
        let object = body.as_object_mut().expect("validated body");
        match request.operation {
            Operation::Generate | Operation::WebSocket => {
                // The Codex backend stores nothing and only streams. Reference: CLIProxyAPI
                // codex_openai-responses_request.go, which also runs on native Responses requests.
                object.insert("store".into(), false.into());
                object.insert("stream".into(), true.into());
                object.entry("instructions").or_insert_with(|| "".into());
                // The backend takes the limit but refuses one below 16, which a one-token probe asks for. A legacy
                // limit fills it in when unset. Reference: CLIProxyAPI 01b24f1f, ConvertOpenAIResponsesRequestToCodex.
                if object.get("max_output_tokens").is_none_or(Value::is_null) {
                    let legacy =
                        ["max_completion_tokens", "max_tokens"].iter().find_map(|key| object.get(*key)?.as_u64());
                    if let Some(limit) = legacy {
                        object.insert("max_output_tokens".into(), limit.into());
                    }
                }
                if let Some(limit) =
                    object.get_mut("max_output_tokens").filter(|limit| limit.as_u64().is_some_and(|n| n < 16))
                {
                    *limit = 16.into();
                }
                for key in [
                    "max_completion_tokens",
                    "max_tokens",
                    "temperature",
                    "top_p",
                    "safety_identifier",
                    "prompt_cache_retention",
                    "user",
                    "truncation",
                    "background",
                ] {
                    object.remove(key);
                }
                if request.native {
                    // Nothing is stored, so only encrypted reasoning carries the model's state into the next turn,
                    // whether the client replays it or proxi does from history. Reference: CLIProxyAPI
                    // setCodexRequiredInclude.
                    encrypted_reasoning(object);
                } else {
                    reasoning_defaults(object);
                }
                // Codex asks for reasoning summaries alongside the answer this way. The rest of `stream_options`
                // belongs to the public API. Reference: CLIProxyAPI codex_executor_stream.go.
                let delivery = object
                    .remove("stream_options")
                    .and_then(|mut options| options.as_object_mut()?.remove("reasoning_summary_delivery"));
                if let Some(delivery) = delivery {
                    object.insert("stream_options".into(), json!({ "reasoning_summary_delivery": delivery }));
                }
                // A WebSocket `generate: false` prewarms the connection without generating.
                if request.operation == Operation::Generate {
                    object.remove("generate");
                }
                input_items(&mut body);
                if let Some(items) = body["input"].as_array_mut() {
                    items.retain(|item| !wrapped_reasoning(item));
                    items.iter_mut().for_each(unstored);
                }
                let lite = responses_lite(request.headers, &body);
                reconcile_web_search(&mut body, lite);
                image_tool(&mut body, lite, request.model, credentials);
                strip_image_complexity(&mut body);
                parallel_tool_calls(&mut body, lite, request.operation == Operation::WebSocket);
                schema::clean_body_tools(&mut body);
                if request.operation == Operation::WebSocket {
                    let object = body.as_object_mut().expect("validated body");
                    object.remove("stream");
                    object.insert("type".into(), "response.create".into());
                }
            }
            Operation::Compact => {
                // Compaction gets the same instructions, parallel tool calls, and tool schemas as a turn. Reference:
                // CLIProxyAPI CodexExecutor compact path in codex_executor_execute.go.
                object.remove("stream");
                object.remove("previous_response_id");
                object.entry("instructions").or_insert_with(|| "".into());
                // Another provider's reasoning is dropped as for a turn, or the backend refuses the whole compaction.
                // Reference: CLIProxyAPI executeCompact, which runs the turn's reasoning sanitizer.
                if let Some(input) = body["input"].as_array_mut() {
                    input.retain(|item| item["type"] != "compaction_trigger" && !wrapped_reasoning(item));
                }
                let lite = responses_lite(request.headers, &body);
                reconcile_web_search(&mut body, lite);
                parallel_tool_calls(&mut body, lite, false);
                schema::clean_body_tools(&mut body);
            }
            Operation::Search => {
                object.remove("prompt_cache_key");
                object.remove("prompt_cache_retention");
            }
            Operation::CountTokens => {}
        }
        let mut headers = HeaderMap::new();
        insert(&mut headers, "authorization", &format!("Bearer {}", credentials.access_token.expose()))?;
        insert(&mut headers, "user-agent", &self.user_agent())?;
        insert(&mut headers, "originator", "codex-tui")?;
        insert(&mut headers, "content-type", "application/json")?;
        insert(&mut headers, "accept", if request.stream { "text/event-stream" } else { "application/json" })?;
        if let Some(id) = &credentials.account_id {
            insert(&mut headers, "chatgpt-account-id", id)?;
        }
        for name in [
            "version",
            "session_id",
            "session-id",
            "thread-id",
            "x-codex-turn-metadata",
            "x-codex-turn-state",
            "x-client-request-id",
            "x-codex-beta-features",
            "x-codex-window-id",
            "x-openai-internal-codex-responses-lite",
        ] {
            if let Some(value) = header(request.headers, name) {
                insert(&mut headers, name, value)?;
            }
        }
        // Codex can repeat these, and every nonblank line counts. Reference: CLIProxyAPI b2e9927f,
        // ensureMultiValueHeader.
        for name in ["x-codex-exclude", "x-codex-exclude-stream-fields"] {
            for value in request.headers.get_all(name).iter().filter_map(|value| value.to_str().ok()) {
                let value = value.trim();
                if !value.is_empty() {
                    let value = axum::http::HeaderValue::from_str(value)
                        .map_err(|_| Error::InvalidRequest(format!("invalid {name} header")))?;
                    headers.append(name, value);
                }
            }
        }
        if !headers.contains_key("session_id") && !headers.contains_key("session-id") {
            // ChatGPT routes a session to its prompt cache. Codex sends its cache key as the session.
            let session = body["prompt_cache_key"].as_str().unwrap_or(request.session_id);
            insert(&mut headers, "session_id", session)?;
        }
        if request.operation != Operation::Search {
            insert(&mut headers, "x-codex-routing-hint", &routing_hint(request.model, &body))?;
        }
        if request.operation == Operation::WebSocket {
            // A newer Codex names a newer protocol date, which the backend may need. Reference: CLIProxyAPI
            // codex_websockets_request.go.
            let beta = header(request.headers, "openai-beta").filter(|beta| beta.contains("responses_websockets="));
            insert(&mut headers, "openai-beta", beta.unwrap_or("responses_websockets=2026-02-06"))?;
        }
        Ok(PreparedRequest { url: format!("{}{path}", self.base_url), headers, body, restore })
    }

    fn fit_images(&self, body: &mut Value, sent: &Value, setting: ImageGeneration) {
        fit_images(body, sent, setting);
    }
    fn classify(&self, status: u16, headers: &HeaderMap, body: &Value) -> super::Failure {
        classify(status, headers, body)
    }
    fn repair(&self, status: u16, error: &Value, body: &Value) -> Option<Value> {
        without_foreign_reasoning(status, error, body)
    }

    /// Reads the account's Codex model list, as the Codex client does at startup.
    fn list_models<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
    ) -> BoxFuture<'a, Result<Option<Vec<Value>>>> {
        Box::pin(async move {
            let request = self
                .backend(client, wreq::Method::GET, format!("{}/models", self.base_url), credentials)
                .query(&[("client_version", CODEX_VERSION)]);
            let value = super::json(request.send().await.map_err(Error::Transport)?).await?;
            let models = value["models"].as_array().ok_or_else(|| Error::Upstream {
                status: 502,
                message: "Codex model list has no models array".into(),
                retry_after: None,
            })?;
            Ok(Some(models.iter().filter_map(codex_entry).collect()))
        })
    }

    fn check<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
    ) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let count = self.list_models(client, credentials).await?.map_or(0, |models| models.len());
            let identity = super::signed_in(credentials.email.as_deref(), plan_type(credentials).as_deref());
            Ok(identity.into_iter().chain([format!("{count} models available")]).collect())
        })
    }

    fn usage_from_headers(&self, headers: &HeaderMap) -> Option<crate::usage::Usage> {
        usage::from_headers(headers)
    }

    fn usage_from_event(&self, event: &Value) -> Option<crate::usage::Usage> {
        (event["type"] == "codex.rate_limits").then(|| usage::from_limits(&event["rate_limits"])).flatten()
    }

    /// The usage Codex shows in its status, and the account's banked resets. Reference: CLIProxyAPI
    /// codex_quota.go; the endpoints are undocumented. A reset's ID and expiry never change, so the list in `known`
    /// is kept while the usage reading still counts as many resets, and listed again once a reset is granted,
    /// spent, or lapses.
    fn read_usage<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
        known: Option<&'a crate::usage::Usage>,
    ) -> BoxFuture<'a, Result<Option<crate::usage::Usage>>> {
        Box::pin(async move {
            let request = self.backend(client, wreq::Method::GET, self.wham("usage"), credentials);
            let value = super::json(request.send().await.map_err(Error::Transport)?).await?;
            let mut usage = usage::from_usage(&value);
            let mut credits_report = None;
            let banked = value["rate_limit_reset_credits"]["available_count"].as_u64().unwrap_or(0);
            let known = known.filter(|known| {
                banked > 0
                    && known.resets_read.is_some()
                    && u64::try_from(known.resets.len()).is_ok_and(|count| count == banked)
            });
            if let Some(known) = known {
                usage.resets = known.resets.clone();
                usage.resets_read = known.resets_read;
                credits_report = known.report.as_ref().and_then(|report| report.credits.clone());
            } else if banked > 0 {
                let request =
                    self.backend(client, wreq::Method::GET, self.wham("rate-limit-reset-credits"), credentials);
                match request.send().await {
                    Ok(response) => match super::json(response).await {
                        Ok(credits) => {
                            usage.resets = usage::resets(&credits);
                            usage.resets_read = Some(chrono::Utc::now());
                            credits_report = Some(credits);
                        }
                        Err(error) => {
                            tracing::warn!("could not read Codex banked reset credits: {error}");
                            usage.retry_after = error.retry_after();
                        }
                    },
                    Err(error) => {
                        tracing::warn!("could not read Codex banked reset credits: {error}");
                    }
                }
            }
            usage.report = Some(crate::usage::QuotaReport { usage: value, credits: credits_report });
            Ok(Some(usage))
        })
    }

    /// Names the reset to spend, or the backend picks one itself and the reset about to expire could still lapse.
    /// Reference: CLIProxyAPI Management Center 80a3727e, consumeCodexRateLimitResetCredit.
    fn redeem_reset<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
        id: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            // Derive a deterministic UUID from the credit ID so multiple proxi hosts racing on the same expiring
            // reset stay idempotent instead of consuming a second credit.
            let request_id =
                uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, format!("proxi:codex-reset:{id}").as_bytes());
            let request = self
                .backend(client, wreq::Method::POST, self.wham("rate-limit-reset-credits/consume"), credentials)
                .json(&json!({"redeem_request_id": request_id.to_string(), "credit_id": id}));
            let value = super::json(request.send().await.map_err(Error::Transport)?).await?;
            match value["code"].as_str() {
                Some("reset" | "already_redeemed") => Ok(()),
                code => Err(Error::Upstream {
                    status: 502,
                    message: format!("the reset was not confirmed: {}", code.unwrap_or("no answer")),
                    retry_after: None,
                }),
            }
        })
    }

    /// Codex access tokens last about ten days. Reference: CLIProxyAPI CodexAuthenticator.RefreshLead.
    /// ChatGPT invalidates its nominal ten-day tokens early, so they are refreshed four days ahead. Reference:
    /// CLIProxyAPI CodexOuterRefreshLead.
    fn refresh_lead(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(96 * 3600))
    }

    fn import_credentials(&self, value: Value) -> Result<Credentials> {
        // `codex` is CLIProxyAPI's name for these files.
        if let Some(kind) = value["type"].as_str()
            && !matches!(kind, "codex" | "openai-oauth")
        {
            return Err(Error::Authentication("credential file belongs to another provider".into()));
        }
        let tokens = value.get("tokens").filter(|tokens| tokens.is_object()).unwrap_or(&value);
        let access = string(tokens, "access_token").unwrap_or_default();
        let identity = string(tokens, "id_token").map(|token| claims(&token)).unwrap_or_else(|| claims(&access));
        let credentials = Credentials {
            access_token: Secret::new(access.clone()),
            refresh_token: string(tokens, "refresh_token").map(Secret::new),
            expires_at: timestamp(&value["expired"])
                .or_else(|| timestamp(&value["expires_at"]))
                .or_else(|| timestamp(&claims(&access)["exp"])),
            account_id: string(tokens, "account_id")
                .or_else(|| string(&identity["https://api.openai.com/auth"], "chatgpt_account_id")),
            email: string(&value, "email").or_else(|| string(&identity, "email")),
            refreshed_at: timestamp(&value["last_refresh"]),
            ..Credentials::default()
        };
        credentials.validate()?;
        Ok(credentials)
    }

    fn oauth(&self) -> Option<OAuthConfig> {
        Some(OAuthConfig {
            authorize_url: "https://auth.openai.com/oauth/authorize",
            token_url: self.token_url.clone(),
            client_id: "app_EMoamEEZ73f0CkXaXp7hrann".into(),
            redirect_uri: "http://localhost:1455/auth/callback",
            redirect_parameter: "redirect_uri",
            scope: "openid email profile offline_access",
            refresh_scope: Some("openid profile email"),
            resource: None,
            encoding: Encoding::Form,
            token_state: false,
            extra_authorize: vec![
                ("id_token_add_organizations".into(), "true".into()),
                ("codex_cli_simplified_flow".into(), "true".into()),
                ("prompt".into(), "login".into()),
            ],
        })
    }

    fn device(&self) -> Option<oauth::DeviceConfig> {
        Some(oauth::DeviceConfig {
            user_code_url: "https://auth.openai.com/api/accounts/deviceauth/usercode".into(),
            poll_url: "https://auth.openai.com/api/accounts/deviceauth/token".into(),
            verification_url: "https://auth.openai.com/codex/device".into(),
            redirect_uri: "https://auth.openai.com/deviceauth/callback",
        })
    }

    fn refresh<'a>(
        &'a self,
        _client: &'a wreq::Client,
        credentials: &'a Credentials,
        _force: bool,
    ) -> BoxFuture<'a, Result<Credentials>> {
        Box::pin(async move {
            parse_tokens(
                &oauth::refresh_token(
                    self.http_profile(),
                    &self.oauth().expect("subscription OAuth config"),
                    credentials,
                )
                .await?,
                Some(credentials),
            )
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
            parse_tokens(
                &oauth::exchange_token(
                    client,
                    &self.oauth().expect("subscription OAuth config"),
                    &authorization.code,
                    verifier,
                    state,
                )
                .await?,
                None,
            )
        })
    }
}

/// Codex models always reason, and the backend keeps no state between turns. A request translated for the public API
/// asks for medium reasoning when its client said nothing, and, as Codex does, always for reasoning summaries and for
/// the encrypted reasoning that carries the model's state into the next turn.
fn reasoning_defaults(object: &mut Map<String, Value>) {
    encrypted_reasoning(object);
    let effort = match object.get("reasoning") {
        Some(reasoning) => reasoning.get("effort").cloned(),
        None => Some(Level::Medium.as_str().into()),
    };
    let mut reasoning = json!({ "summary": "auto" });
    if let Some(effort) = effort {
        reasoning["effort"] = effort;
    }
    object.insert("reasoning".into(), reasoning);
}

fn encrypted_reasoning(object: &mut Map<String, Value>) {
    let include = object.entry("include").or_insert_with(|| json!([]));
    if !include.is_array() {
        *include = json!([]);
    }
    let include = include.as_array_mut().expect("include array");
    if !include.iter().any(|item| item == "reasoning.encrypted_content") {
        include.insert(0, "reasoning.encrypted_content".into());
    }
}

/// Fits a request from any Responses client to what the ChatGPT backend accepts, which is narrower than the public
/// API: it refuses explicit prompt caching, `context_management`, the `system` role, blank tool arguments, and the
/// preview names of web search, and knows only the priority tiers. Reference: CLIProxyAPI
/// ConvertOpenAIResponsesRequestToCodex.
fn backend_compatible(body: &mut Value) {
    let Some(object) = body.as_object_mut() else { return };
    object.remove("prompt_cache_options");
    object.remove("context_management");
    match object.get("service_tier").and_then(Value::as_str).map(|tier| tier.trim().to_ascii_lowercase()) {
        Some(tier) if tier == "priority" || tier == "fast" => {
            drop(object.insert("service_tier".into(), "priority".into()))
        }
        Some(tier) if tier == "ultrafast" => drop(object.insert("service_tier".into(), "ultrafast".into())),
        _ => drop(object.remove("service_tier")),
    }
    for item in object.get_mut("input").and_then(Value::as_array_mut).into_iter().flatten() {
        let Some(item) = item.as_object_mut() else { continue };
        item.remove("prompt_cache_breakpoint");
        for field in ["content", "output"] {
            for part in item.get_mut(field).and_then(Value::as_array_mut).into_iter().flatten() {
                if let Some(part) = part.as_object_mut() {
                    part.remove("prompt_cache_breakpoint");
                }
            }
        }
        if item.get("role").is_some_and(|role| role == "system") {
            item.insert("role".into(), "developer".into());
        }
        if item.get("type").is_some_and(|kind| kind == "function_call")
            && item.get("arguments").and_then(Value::as_str).is_some_and(|args| args.trim().is_empty())
        {
            item.insert("arguments".into(), "{}".into());
        }
    }
    let preview = |kind: &mut Value| {
        if matches!(kind.as_str(), Some("web_search_preview" | "web_search_preview_2025_03_11")) {
            *kind = "web_search".into();
        }
    };
    for tool in object.get_mut("tools").and_then(Value::as_array_mut).into_iter().flatten() {
        preview(&mut tool["type"]);
    }
    if let Some(choice) = object.get_mut("tool_choice").filter(|choice| choice.is_object()) {
        preview(&mut choice["type"]);
        for tool in choice.get_mut("tools").and_then(Value::as_array_mut).into_iter().flatten() {
            preview(&mut tool["type"]);
        }
    }
}

/// The ChatGPT backend and the public Responses API read inline audio only as a data URL beside the part's type, not
/// Chat's nested `input_audio` object. The rewrite keeps the bytes and the order of the parts, and leaves a part that already has a
/// URL or has no data. Reference: CLIProxyAPI 3401d71e and feeed5ea, NormalizeCodexInputAudioDoc and
/// codexInputAudioMIMEType.
fn inline_audio(body: &mut Value) {
    let items = body["input"].as_array_mut().into_iter().flatten();
    let parts = items.filter_map(|item| item.get_mut("content")?.as_array_mut()).flatten();
    for part in parts.filter(|part| part["type"] == "input_audio") {
        if part["audio_url"].as_str().is_some_and(|url| !url.trim().is_empty()) {
            continue;
        }
        let filled = |value: &Value| value.as_str().map(str::trim).filter(|text| !text.is_empty()).map(String::from);
        let Some(data) = filled(&part["input_audio"]["data"]).or_else(|| filled(&part["data"])) else { continue };
        let url = if data.get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:")) {
            data
        } else {
            let format = [
                &part["input_audio"]["format"],
                &part["input_audio"]["mime_type"],
                &part["format"],
                &part["mime_type"],
            ]
            .into_iter()
            .find_map(filled)
            .unwrap_or_default()
            .to_ascii_lowercase();
            let mime = match format.as_str() {
                mime if mime.contains('/') => mime.to_string(),
                "" | "wav" => "audio/wav".into(),
                "mp3" | "mpeg" => "audio/mpeg".into(),
                "m4a" | "mp4" => "audio/mp4".into(),
                "pcm16" | "pcm" => "audio/pcm".into(),
                "g711_ulaw" | "g711_alaw" => "audio/basic".into(),
                other => format!("audio/{other}"),
            };
            format!("data:{mime};base64,{data}")
        };
        *part = json!({"type": "input_audio", "audio_url": url});
    }
}

/// Codex names the model and any requested service tier in a header on every ChatGPT backend request. A copy a
/// native client sent names the model it asked for, so it is replaced. Reference: Codex build_routing_hint_header
/// and CLIProxyAPI applyCodexRoutingHint.
fn routing_hint(model: &str, body: &Value) -> String {
    match body["service_tier"].as_str().map(str::trim).filter(|tier| !tier.is_empty()) {
        Some(tier) => format!("model={model};tier={tier}"),
        None => format!("model={model}"),
    }
}

/// Encrypted reasoning only verifies on the account that produced it. After a failover, the conversation
/// continues without it. Reference: CLIProxyAPI issue #6420.
fn without_foreign_reasoning(status: u16, error: &Value, body: &Value) -> Option<Value> {
    if status != 400 {
        return None;
    }
    let text = error.to_string().to_ascii_lowercase();
    if !(text.contains("invalid_encrypted_content")
        || (text.contains("encrypted content") && text.contains("could not be verified")))
    {
        return None;
    }
    let mut body = body.clone();
    let items = body["input"].as_array_mut()?;
    let count = items.len();
    items.retain(|item| item["type"] != "reasoning");
    (items.len() < count).then_some(body)
}

/// A model entry from the Codex model list. Its reasoning levels and context window describe the model.
/// Reference: CLIProxyAPI internal/modelconfig/model_info.go (`none` sets `zero_allowed`).
fn codex_entry(model: &Value) -> Option<Value> {
    let id = model["slug"].as_str()?;
    let mut levels = Vec::new();
    let mut zero_allowed = false;
    for effort in model["supported_reasoning_levels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|level| level["effort"].as_str().map(str::trim))
    {
        if effort.eq_ignore_ascii_case("none") {
            zero_allowed = true;
        } else if crate::thinking::Level::parse(effort).is_some() {
            levels.push(effort);
        }
    }
    let thinking = if levels.is_empty() && !zero_allowed {
        Value::Null
    } else if zero_allowed {
        json!({ "levels": levels, "zero_allowed": true })
    } else {
        json!({ "levels": levels })
    };
    Some(json!({
        "id": id, "object": "model", "owned_by": "openai", "display_name": model["display_name"],
        "description": model["description"], "context_length": model["context_window"],
        "thinking": thinking, "input_modalities": model["input_modalities"],
        "client": model,
    }))
}

/// The public API's model list does not say which models reason, so reasoning settings are sent when a request
/// asks for them or a translation adds them. A model that does not reason rejects them; the request is retried
/// without them, and the model is remembered so later requests leave them out.
fn without_reasoning(status: u16, error: &Value, body: &Value) -> Option<Value> {
    if status != 400 {
        return None;
    }
    let text = error.to_string().to_ascii_lowercase();
    if !text.contains("not supported with this model") || !(text.contains("reasoning") || text.contains("encrypted")) {
        return None;
    }
    let mut body = body.clone();
    let object = body.as_object_mut()?;
    let mut removed = object.remove("reasoning").is_some();
    if let Some(include) = object.get_mut("include").and_then(Value::as_array_mut) {
        let count = include.len();
        include.retain(|item| item != "reasoning.encrypted_content");
        removed |= include.len() < count;
        if include.is_empty() {
            object.remove("include");
        }
    }
    if removed && let Some(model) = object.get("model").and_then(Value::as_str) {
        crate::models::learn_no_reasoning(model);
    }
    removed.then_some(body)
}

/// A reasoning model the model list does not describe refuses `temperature` and `top_p`, which translated requests
/// carry from clients that send them for any model.
fn without_sampling(status: u16, error: &Value, body: &Value) -> Option<Value> {
    let param = error["error"]["param"].as_str().unwrap_or_default();
    if status != 400 || !matches!(param, "temperature" | "top_p") {
        return None;
    }
    let mut body = body.clone();
    let object = body.as_object_mut()?;
    let removed = object.remove("temperature").is_some() | object.remove("top_p").is_some();
    removed.then_some(body)
}

fn accepts_model(model: &str) -> bool {
    model.starts_with("gpt-")
        || model.starts_with("codex-")
        || matches!(model, "o1" | "o3" | "o4-mini")
        || model.starts_with("o3-")
}

/// A spent ChatGPT plan: Codex's usage limit, or the allowance a plan shares with other apps. Both cover the whole
/// account, whichever model ran out. Earlier responses name the sharing limit with `_v2`. Reference: CLIProxyAPI
/// 4b6f627d, isCodexAccountQuotaError and isCodexRetryAfterQuotaObject.
fn plan_spent(error: &Value) -> bool {
    // Reference: CLIProxyAPI d13d5ee1. Duplex failures can put the same limit in any of these fields.
    ["type", "code", "error_type"]
        .iter()
        .any(|field| error[*field].as_str().is_some_and(|v| v.trim().eq_ignore_ascii_case("usage_limit_reached")))
        || error["code"].as_str().map(str::trim).is_some_and(|code| {
            code.eq_ignore_ascii_case("subscription_sharing_usage_limit_exceeded")
                || code.eq_ignore_ascii_case("subscription_sharing_v2_usage_limit_exceeded")
        })
}

/// Reference: CLIProxyAPI newCodexStatusErr. Quota exhaustion covers the account until its reset time.
fn classify(status: u16, headers: &HeaderMap, body: &Value) -> super::Failure {
    let error = if body["error"].is_object() { &body["error"] } else { body };
    if plan_spent(error) {
        let now = chrono::Utc::now();
        let reset = error["resets_at"]
            .as_i64()
            .filter(|at| *at > now.timestamp())
            .map(|at| at - now.timestamp())
            .or_else(|| error["resets_in_seconds"].as_i64().filter(|seconds| *seconds > 0))
            .map(|seconds| std::time::Duration::from_secs(seconds as u64))
            .or_else(|| usage::spent_until(headers, now));
        // A spent plan stays spent for hours. Without a reset time, CLIProxyAPI retries the account after 1 s,
        // doubling up to 30 minutes; starting at the cap skips the refusals in between. A reset that comes sooner
        // is still found by the gateway's periodic check of long cooldowns.
        return super::Failure::account(429, Some(reset.unwrap_or(std::time::Duration::from_secs(30 * 60))));
    }
    let code = error["code"].as_str().unwrap_or_default().trim();
    let kind = error["type"].as_str().unwrap_or_default().trim();
    if code.eq_ignore_ascii_case("insufficient_quota")
        || code.eq_ignore_ascii_case("credit_balance_exhausted")
        || kind.eq_ignore_ascii_case("insufficient_quota")
    {
        // An API key without credit stays unusable until billing changes. Reference: CLIProxyAPI b2e33162.
        return super::Failure::account(429, Some(std::time::Duration::from_secs(3600)));
    }
    let message = super::error_message(body).unwrap_or_default().to_ascii_lowercase();
    // Transient capacity cools only the model, for the time the upstream names. It is not an exhausted quota.
    // Reference: CLIProxyAPI 9a35fa12, isCodexTransientCapacityError. The message alone counts only when no code
    // names another cause, so a plain `rate_limit_exceeded` is never read as capacity.
    if [kind, code, error["error_type"].as_str().unwrap_or_default()]
        .iter()
        .any(|v| v.eq_ignore_ascii_case("model_cooldown"))
        || matches!(code, "turn_rate_limit_exceeded" | "model_at_capacity" | "model_is_at_capacity")
        || message.contains("model is at capacity")
        || code.is_empty() && at_capacity(error, &message)
    {
        return super::Failure::from_status(429, headers);
    }
    // For example, ChatGPT accounts reject public API models such as `gpt-4.1`, which an API key can serve.
    if matches!(status, 400 | 404)
        && (error["code"] == "model_not_found"
            || (message.contains("model")
                && ["not supported", "does not exist", "not found", "do not have access"]
                    .iter()
                    .any(|phrase| message.contains(phrase))))
    {
        return super::Failure::unsupported_model(status);
    }
    super::Failure::from_status(status, headers)
}

/// A per-turn admission rejection without a code: a rate limit error that says the service is at capacity.
fn at_capacity(error: &Value, message: &str) -> bool {
    error["type"] == "rate_limit_error" && message.contains("at capacity")
}

/// Models this proxy can serve through Responses. Embedding, speech, image, and other endpoint-specific models
/// are left out of the list.
fn generates(id: &str) -> bool {
    ![
        "embedding",
        "whisper",
        "tts",
        "dall-e",
        "image",
        "moderation",
        "davinci",
        "babbage",
        "transcribe",
        "audio",
        "realtime",
        "search-preview",
    ]
    .iter()
    .any(|part| id.contains(part))
}

/// OpenAI API key. Requests go to the public API without ChatGPT client identity.
pub struct OpenAiApi {
    base_url: String,
}

impl Default for OpenAiApi {
    fn default() -> Self {
        Self::with_endpoint("https://api.openai.com/v1")
    }
}

impl OpenAiApi {
    pub fn with_endpoint(base_url: impl Into<String>) -> Self {
        Self { base_url: base_url.into().trim_end_matches('/').into() }
    }
}

impl Provider for OpenAiApi {
    fn id(&self) -> &'static str {
        "openai-api"
    }
    fn label(&self) -> &'static str {
        "OpenAI"
    }
    fn kind(&self) -> super::Kind {
        super::Kind::ApiKey
    }
    fn format(&self) -> Upstream {
        Upstream::Responses
    }
    fn accepts_model(&self, model: &str) -> bool {
        accepts_model(model)
    }
    /// The public API has no search endpoint, so Codex's web search waits for a ChatGPT account.
    fn handles(&self, operation: Operation) -> bool {
        operation != Operation::Search
    }
    fn local_response(&self, operation: Operation, body: &Value, model: &str) -> Result<Option<Value>> {
        local_count(operation, body, model)
    }
    fn prepare(&self, request: Request<'_>, credentials: &Credentials) -> Result<PreparedRequest> {
        let mut body = request.body;
        body["model"] = request.model.into();
        let path = match request.operation {
            Operation::Generate => "/responses",
            Operation::Compact => "/responses/compact",
            _ => return Err(Error::InvalidRequest("this operation is not supported with an OpenAI API key".into())),
        };
        crate::compaction::expand_own(&mut body)?;
        inline_audio(&mut body);
        clamp_efforts(&mut body, request.model);
        let object = body.as_object_mut().expect("validated body");
        if request.operation == Operation::Compact {
            object.remove("stream");
            object.remove("previous_response_id");
        } else {
            object.insert("stream".into(), request.stream.into());
        }
        if let Some(items) = body["input"].as_array_mut() {
            // Another provider's reasoning state and compaction markers are not valid OpenAI input.
            items.retain(|item| item["type"] != "compaction_trigger" && !wrapped_reasoning(item));
        }
        schema::clean_body_tools(&mut body);
        let mut headers = HeaderMap::new();
        insert(&mut headers, "authorization", &format!("Bearer {}", credentials.access_token.expose()))?;
        insert(&mut headers, "content-type", "application/json")?;
        insert(&mut headers, "accept", if request.stream { "text/event-stream" } else { "application/json" })?;
        for name in ["openai-organization", "openai-project", "x-client-request-id"] {
            if let Some(value) = header(request.headers, name) {
                insert(&mut headers, name, value)?;
            }
        }
        Ok(PreparedRequest { url: format!("{}{path}", self.base_url), headers, body, restore: None })
    }
    fn fit_images(&self, body: &mut Value, sent: &Value, setting: ImageGeneration) {
        fit_images(body, sent, setting);
    }
    fn classify(&self, status: u16, headers: &HeaderMap, body: &Value) -> super::Failure {
        classify(status, headers, body)
    }
    fn repair(&self, status: u16, error: &Value, body: &Value) -> Option<Value> {
        without_foreign_reasoning(status, error, body)
            .or_else(|| without_reasoning(status, error, body))
            .or_else(|| without_sampling(status, error, body))
    }
    fn list_models<'a>(
        &'a self,
        client: &'a wreq::Client,
        credentials: &'a Credentials,
    ) -> BoxFuture<'a, Result<Option<Vec<Value>>>> {
        Box::pin(async move {
            let response = client
                .get(format!("{}/models", self.base_url))
                .bearer_auth(credentials.access_token.expose())
                .timeout(std::time::Duration::from_secs(20))
                .send()
                .await
                .map_err(Error::Transport)?;
            let value = super::model_list(response).await?;
            Ok(Some(
                value["data"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|model| {
                        let id = model["id"].as_str().filter(|id| generates(id))?;
                        Some(json!({"id":id,"object":"model","created":model["created"],"owned_by":model["owned_by"]}))
                    })
                    .collect(),
            ))
        })
    }
    fn import_credentials(&self, value: Value) -> Result<Credentials> {
        super::import_api_key(&value, &["OPENAI_API_KEY"])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spent_quota_without_a_reset_time_waits_for_the_spent_window_or_half_an_hour() {
        let body = json!({"error":{"type":"usage_limit_reached","message":"The usage limit has been reached"}});
        let failure = classify(429, &HeaderMap::new(), &body);
        assert_eq!(failure.scope, super::super::Scope::Account);
        assert_eq!(failure.retry_after, Some(std::time::Duration::from_secs(30 * 60)));
        // The headers name the window that ran out and when it resets.
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("x-codex-primary-used-percent", "100"),
            ("x-codex-primary-window-minutes", "300"),
            ("x-codex-primary-reset-after-seconds", "7200"),
            ("x-codex-secondary-used-percent", "40"),
            ("x-codex-secondary-window-minutes", "10080"),
            ("x-codex-secondary-reset-after-seconds", "400000"),
        ] {
            headers.insert(name, value.parse().unwrap());
        }
        let wait = classify(429, &headers, &body).retry_after.unwrap().as_secs();
        assert!((7190..=7200).contains(&wait), "{wait}");
    }

    #[test]
    fn codex_model_none_reasoning_level_marks_zero_allowed() {
        let model = json!({
            "slug": "gpt-test-none",
            "supported_reasoning_levels": [
                {"effort": "none"},
                {"effort": "low"},
                {"effort": "high"}
            ]
        });
        let entry = codex_entry(&model).unwrap();
        assert_eq!(entry["thinking"], json!({"levels": ["low", "high"], "zero_allowed": true}));
    }
}
