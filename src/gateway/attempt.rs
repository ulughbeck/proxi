//! One client request, tried on each candidate account in turn until one answers.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::routing::{Attempt, PoolState, Tries, transient};
use super::stream::{Collected, Health, Refusal, StreamState, collect};
use super::{Gateway, MAX_RESPONSE};
use crate::auth::oauth::read_body;
use crate::auth::{Account, Credentials};
use crate::formats;
use crate::ir::{self, Aggregate, Event, Format, Upstream};
use crate::observability::{AttemptTrace, Outcome, Trace};
use crate::providers::{Failure, Operation, Provider, Restore, Scope};
use crate::thinking::Thinking;
use crate::{Error, Result};

const MAX_ERROR_BODY: usize = 256 * 1024;
const MAX_ERROR_MESSAGE: usize = 4096;
/// The pause before trying the only account again after a server error.
const RETRY_ALONE_DELAY: Duration = Duration::from_millis(500);

/// One provider's upstream request, built once and reused for each of its accounts.
pub(super) struct Plan {
    provider: &'static str,
    pub(super) target: Upstream,
    /// What this provider is asked to do. A compaction trigger becomes `Compact` on an upstream that does not compact
    /// by itself.
    pub(super) requested: Operation,
    /// The provider answers a trigger with a separate compaction instead of a generated turn.
    separate_compaction: bool,
    /// What is sent upstream for it.
    operation: Operation,
    pub(super) model: String,
    pub(super) native: bool,
    body: Arc<Value>,
    pub(super) request: ir::Request,
    stream: bool,
}

impl Plan {
    fn new(provider: &dyn Provider, call: &Call<'_>, thinking: Option<Thinking>) -> Result<Self> {
        let source = call.source;
        let target = provider.format();
        let separate_compaction = call.compaction_trigger && !provider.compacts_inline();
        let requested = if separate_compaction { Operation::Compact } else { call.operation };
        let upstream_operation = provider.upstream_operation(requested);
        let model = call.model.to_string();
        // Share the original until a rewrite is needed. Reference: CLIProxyAPI bdfbde68 and b50ad772.
        let input = provider.input(source, requested, call.body)?.map(Arc::new).unwrap_or_else(|| call.body.clone());
        let native = target.format() == source;
        let (mut body, request) =
            if native || !matches!(upstream_operation, Operation::Generate | Operation::CountTokens) {
                // Native fields pass through. Only a model suffix replaces their reasoning settings.
                let mut body = input;
                // A Gemini client names the model and streaming in its URL. The route carries them in the body for
                // the gateway, and Gemini refuses them there as unknown fields.
                if source == Format::Gemini
                    && let Some(fields) = Arc::make_mut(&mut body).as_object_mut()
                {
                    fields.remove("model");
                    fields.remove("stream");
                }
                if let Some(thinking) = thinking {
                    crate::thinking::apply(target, Arc::make_mut(&mut body), thinking, &model);
                }
                (body, ir::Request::default())
            } else {
                let (body, request) = formats::translate(source, target, &input, &model, thinking)?;
                (Arc::new(body), request)
            };
        if !native
            && target == Upstream::Responses
            && upstream_operation == Operation::Generate
            && body["prompt_cache_key"].is_null()
            && let Some(key) = prompt_cache_key(source, call.headers, call.body, &model)
        {
            Arc::make_mut(&mut body)["prompt_cache_key"] = key.into();
        }
        let relay = call.stream && !separate_compaction;
        let stream =
            streams(upstream_operation) && (relay || !native || provider.requires_stream(upstream_operation, &model));
        Ok(Self {
            provider: provider.id(),
            target,
            requested,
            separate_compaction,
            operation: upstream_operation,
            model,
            native,
            body,
            request,
            stream,
        })
    }
}

/// A stable cache key for a translated conversation, so the upstream reuses its prompt cache across turns. Claude
/// Code's subagents share one session, so each agent gets its own key. Reference: CLIProxyAPI
/// ClaudeCodePromptCache.
fn prompt_cache_key(source: Format, headers: &HeaderMap, body: &Value, model: &str) -> Option<String> {
    // Reference: CLIProxyAPI f0c45db8. Claude Code identifies an agent before the generic key and session rules.
    let claude = (source == Format::Claude)
        .then(|| {
            crate::providers::header(headers, "x-claude-code-session-id")
                .map(String::from)
                .or_else(|| metadata_session(body))
        })
        .flatten();
    let caller = super::http::client_key(headers).filter(|key| !key.is_empty());
    let scope = if let Some(session) = claude {
        let agent = crate::providers::header(headers, "x-claude-code-agent-id").unwrap_or("main");
        format!("claude:{session}:agent:{agent}")
    } else if let Some(key) = body["prompt_cache_key"].as_str().map(str::trim).filter(|v| !v.is_empty()) {
        return Some(key.into());
    } else if let Some(session) = session_identity(headers, body) {
        session
    } else if source == Format::Chat && caller.is_some() {
        "chat".into()
    } else {
        return None;
    };
    let caller = Sha256::digest(caller.unwrap_or_default().as_bytes());
    let name = format!("proxi:prompt-cache\0{caller:x}\0{model}\0{scope}");
    Some(uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, name.as_bytes()).to_string())
}

/// The session in a Claude client's `metadata.user_id`: a JSON object, or the older `..._session_<id>` form.
fn metadata_session(body: &Value) -> Option<String> {
    let user = body["metadata"]["user_id"].as_str()?;
    if user.starts_with('{') {
        let value: Value = serde_json::from_str(user).ok()?;
        return value["session_id"].as_str().map(str::trim).filter(|id| !id.is_empty()).map(String::from);
    }
    let (_, session) = user.rsplit_once("_session_")?;
    (!session.is_empty() && session.bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b'-'))
        .then(|| session.to_string())
}

/// The conversation Antigravity's CLI names in its system prompt. Pointed straight at the Gemini API, it sends no
/// session field or header. The ID counts only beside the app data directory, and with an artifact directory that ends
/// in `brain/<the same ID>`, all within 20 lines. The last such group wins, since a prompt can quote an earlier one.
/// A session the body names itself comes first. Reference: CLIProxyAPI a78e23ba,
/// AntigravitySystemInstructionSessionID.
fn antigravity_conversation(body: &Value) -> Option<String> {
    let named = |field: &&str| body[*field].as_str().is_some_and(|id| !id.trim().is_empty());
    if ["session_id", "sessionId"].iter().any(named) {
        return None;
    }
    let system = ["systemInstruction", "system_instruction"].into_iter().find_map(|field| body.get(field))?;
    let texts: Vec<&str> = match (system.as_str(), system["parts"].as_array()) {
        (Some(text), _) => vec![text],
        (_, Some(parts)) => parts.iter().filter_map(|part| part["text"].as_str()).collect(),
        _ => system["text"].as_str().into_iter().collect(),
    };
    let mut conversation = None;
    // The latest value of each line, with the line it was on.
    let mut group = [None::<(usize, &str)>; 3];
    for (line, text) in texts.into_iter().flat_map(str::lines).enumerate() {
        let prefixes = ["App Data Directory:", "Conversation ID:", "Artifact Directory Path:"];
        let found = prefixes.iter().enumerate().find_map(|(at, prefix)| Some((at, text.trim().strip_prefix(prefix)?)));
        let Some((at, value)) = found else { continue };
        group[at] = Some((line, value.trim())).filter(|(_, value)| !value.is_empty());
        let [Some((first, _)), Some((second, id)), Some((third, artifacts))] = group else { continue };
        let near = first.max(second).max(third) - first.min(second).min(third) <= 20;
        let mut path = artifacts.trim_end_matches(['/', '\\']).rsplit(['/', '\\']);
        if near
            && id.len() == 36
            && uuid::Uuid::try_parse(id).is_ok()
            && path.next().is_some_and(|last| last.eq_ignore_ascii_case(id))
            && path.next().is_some_and(|parent| parent.eq_ignore_ascii_case("brain"))
            && path.next().is_some()
        {
            conversation = Some(id.to_ascii_lowercase());
        }
    }
    conversation
}

pub(crate) fn session_identity(headers: &HeaderMap, body: &Value) -> Option<String> {
    fn valid(id: &str) -> Option<&str> {
        let id = id.trim();
        (!id.is_empty() && id.len() <= 4096 && !id.chars().any(char::is_control)).then_some(id)
    }
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok()).and_then(valid);
    let metadata = metadata_session(body);
    let antigravity = antigravity_conversation(body);
    // Reference: CLIProxyAPI ExtractSessionInfo at 9717e325. Request IDs are deliberately excluded: clients
    // can change them on every turn, which would split a conversation's cache across accounts.
    let session = header("x-claude-code-session-id")
        .or_else(|| metadata.as_deref().and_then(valid))
        .or_else(|| ["session_id", "session-id", "x-http-session-id"].into_iter().find_map(header))
        .or(antigravity.as_deref())
        .or_else(|| {
            ["x-session-id", "x-session-affinity", "x-slot-session-id", "x-conversation-id", "x-thread-id", "thread-id"]
                .into_iter()
                .find_map(header)
        })
        .or_else(|| {
            ["thread_id", "session_id", "sessionId", "prompt_cache_key", "conversation", "conversation_id", "chat_id"]
                .into_iter()
                .find_map(|field| body[field].as_str().and_then(valid))
        })
        .or_else(|| body["conversation"]["id"].as_str().and_then(valid))
        .or_else(|| body["labels"]["conversation_id"].as_str().and_then(valid))?;
    Some(format!("{:x}", Sha256::digest(session.as_bytes())))
}

/// Whether the request comes from an official Codex client, by its user agent or originator, or by the headers only
/// Codex sends, which identify one launched with a custom originator. Reference: CLIProxyAPI ae65e26d, d71e9dcd and
/// e427d6be, isCodexResponsesClientRequest and IsCodexClientUserAgent.
pub(crate) fn codex_client(headers: &HeaderMap) -> bool {
    let value = |name: &str| headers.get(name).and_then(|value| value.to_str().ok()).map(str::trim).unwrap_or_default();
    let agent = value("user-agent");
    let lower_agent = agent.to_ascii_lowercase();
    if agent.starts_with("Codex Desktop/")
        || agent.starts_with("codex-tui/")
        || agent == "codex_cli_rs"
        || agent.starts_with("codex_cli_rs/")
        || agent.starts_with("codex_exec/")
        || lower_agent.contains("codex-acp")
        || lower_agent.contains("codex_acp")
    {
        return true;
    }
    let originator = value("originator").to_ascii_lowercase();
    ["codex desktop", "codex-tui", "codex_cli_rs", "codex-acp", "codex_acp"]
        .iter()
        .any(|name| originator == *name || originator.strip_prefix(name).is_some_and(|rest| rest.starts_with('/')))
        || !value("x-codex-window-id").is_empty()
        || !value("x-codex-turn-metadata").is_empty()
}

/// The thread a Codex auto-review reviews, identified like a session.
pub(crate) fn review_parent(headers: &HeaderMap) -> Option<String> {
    let value = |name: &str| headers.get(name).and_then(|value| value.to_str().ok()).map(str::trim);
    if !value("x-openai-subagent").is_some_and(|agent| agent.eq_ignore_ascii_case("guardian")) {
        return None;
    }
    let parent = value("x-codex-parent-thread-id").filter(|parent| !parent.is_empty() && parent.len() <= 4096)?;
    Some(format!("{:x}", Sha256::digest(parent.as_bytes())))
}

/// One client request, shared by every account attempt.
struct Call<'a> {
    source: Format,
    operation: Operation,
    headers: &'a HeaderMap,
    /// The client body, after continuation history is resolved.
    body: &'a Arc<Value>,
    /// The model without its provider prefix.
    model: &'a str,
    /// The model with it, and the one account that can read the conversation, if it was compacted on one.
    route: &'a str,
    writer: Option<&'a str>,
    stream: bool,
    /// A Responses request whose input asks for the conversation to be compacted.
    compaction_trigger: bool,
    session: &'a str,
    binding: Option<&'a str>,
    capture: Option<&'a crate::history::Capture>,
    trace: &'a Trace,
    /// No other account can take the request.
    alone: bool,
}

/// Whether a server error leaves the account in use: when no other account can take the request, or when the request
/// is a side one such as compaction or token counting, whose failure says nothing about generating on the account.
/// The request still moves to another account if there is one. Reference: CLIProxyAPI
/// isResponsesCompactAvailabilityNeutralError.
fn keeps(call: &Call<'_>, plan: &Plan) -> bool {
    call.alone || plan.operation != Operation::Generate
}

/// The model a client named, without its reasoning suffix and with any alias resolved, and the suffix's reasoning.
/// Routing, session bindings, and response history all key on it.
pub(crate) fn routed(requested: &str) -> (String, Option<crate::thinking::Thinking>) {
    let (model, thinking) = crate::thinking::split_suffix(requested);
    (crate::models::client::unalias(&model).unwrap_or(model), thinking)
}

fn streams(operation: Operation) -> bool {
    operation == Operation::Generate
}

/// The upstream's error text, bounded.
pub(crate) fn upstream_message(body: &Value) -> Option<String> {
    let text = crate::providers::error_message(body)?;
    let mut end = text.len().min(MAX_ERROR_MESSAGE);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Some(text[..end].to_string())
}

/// How one try on an account ended without an answer.
enum Halt {
    /// The same account is asked again after this pause.
    Again(Duration),
    Over(Attempt),
}

impl<T: Into<Attempt>> From<T> for Halt {
    fn from(attempt: T) -> Self {
        Self::Over(attempt.into())
    }
}

impl Gateway {
    /// The account's token. An authentication failure (such as a dead refresh token) keeps the account out of
    /// rotation until its login changes so clients see 401 rather than a fake 429 cooldown; a temporary failure rests
    /// the account for as long as the upstream asked, or a minute.
    pub(crate) async fn credentials(
        &self,
        account: &Arc<Account>,
        client: &wreq::Client,
        rejected: Option<&str>,
    ) -> std::result::Result<Credentials, Attempt> {
        account.credentials(client, rejected).await.map_err(|error| {
            tracing::warn!(account = %account.id, "credentials unavailable: {error}");
            if matches!(error, Error::Authentication(_)) {
                self.credentials_rejected(account, account.login());
            } else {
                let wait = error.retry_after().unwrap_or(Duration::from_secs(60));
                let failure = Failure::account(503, Some(wait));
                self.credentials_unavailable(account, &failure);
            }
            Attempt::Next(error)
        })
    }

    /// The provider could not build a request from the account's credentials, as when a Google account has no
    /// project yet. Nothing was sent, so the account rests a minute and another one takes the request. Any other
    /// error is about the request itself. Reference: CLIProxyAPI 33130f18, which moves to the next auth.
    pub(crate) fn unprepared(&self, account: &Account, error: Error) -> Attempt {
        if !matches!(error, Error::Authentication(_)) {
            return Attempt::Stop(error);
        }
        tracing::warn!(account = %account.id, "credentials cannot serve the request: {error}");
        self.credentials_unavailable(account, &Failure::account(401, Some(Duration::from_secs(60))));
        Attempt::Next(error)
    }

    /// Sends the plan with this account's token, refreshing it once if the upstream rejects it. `compress` lets the
    /// provider compress the body. The result says whether it did.
    async fn send(
        &self,
        account: &Arc<Account>,
        client: &wreq::Client,
        plan: &Plan,
        body: &Value,
        call: &Call<'_>,
        compress: bool,
    ) -> std::result::Result<(wreq::Response, super::routing::Dispatch, AttemptTrace, Option<Restore>, bool), Attempt>
    {
        let mut credentials = self.credentials(account, client, None).await?;
        let listed = self.listed_variants(account, &plan.model);
        let mut refreshed = false;
        loop {
            let mut prepared = account
                .provider
                .prepare(
                    crate::providers::Request {
                        model: &plan.model,
                        headers: call.headers,
                        body: body.clone(),
                        stream: plan.stream,
                        operation: plan.operation,
                        session_id: call.session,
                        client_session: call.binding.is_some(),
                        native: plan.native,
                        listed: &listed,
                    },
                    &credentials,
                )
                .map_err(|error| self.unprepared(account, error))?;
            let config = self.config();
            account.provider.fit_images(&mut prepared.body, body, config.account(&account.id).image_generation);
            let mut body =
                account.provider.finalize(plan.operation, serde_json::to_vec(&prepared.body).map_err(Error::from)?)?;
            let restore = prepared.restore;
            let mut headers = prepared.headers;
            if !headers.contains_key("content-type") {
                headers.insert("content-type", HeaderValue::from_static("application/json"));
            }
            // The request log records `prepared.body`, so it keeps the plain text.
            let encoded = (compress && !headers.contains_key("content-encoding"))
                .then(|| account.provider.compress(&config, &body))
                .flatten();
            let compressed = encoded.is_some();
            if let Some((encoding, encoded)) = encoded {
                headers.insert("content-encoding", HeaderValue::from_static(encoding));
                body = encoded;
            }
            let dispatch = self.dispatch(account.login());
            let attempt = call.trace.attempt(account, &plan.model, &prepared.body);
            drop(prepared.body);
            let response = match client.post(prepared.url).headers(headers).body(body).send().await {
                Ok(response) => response,
                // No connection means nothing was sent, so another account can take the request.
                Err(error) if error.is_connect() => {
                    attempt.error(&error);
                    attempt.finish(Outcome::ConnectError);
                    tracing::warn!(account = %account.id, "connection failed: {error}; trying another account");
                    return Err(Attempt::Next(Error::Transport(error)));
                }
                // A later transport error can follow an accepted request. Never replay it automatically.
                Err(error) => {
                    attempt.error(&error);
                    attempt.finish(Outcome::TransportError);
                    return Err(Attempt::Stop(Error::Transport(error)));
                }
            };
            attempt.headers(response.status().as_u16(), response.headers());
            // An API key has no refresh token, so its rejection goes straight to the client. A 401 that refuses the
            // account itself, such as a suspension, is read first: no new token fixes it, so none is asked for.
            // Reference: CLIProxyAPI 1d5b7389, ParseAntigravityPolicyErrorForStatus.
            if response.status() == StatusCode::UNAUTHORIZED && !refreshed && credentials.refresh_token.is_some() {
                let (rejection, _) = rejection(response, None, &attempt).await?;
                if account.provider.classify(rejection.0, &rejection.1, &rejection.2).scope == Scope::Credentials {
                    attempt.value(plan.target, &rejection.2);
                    attempt.error(rejected_message(account.provider.id(), &rejection));
                    attempt.finish(Outcome::Rejected);
                    return Err(self.rejected(account, dispatch, call, plan, rejection));
                }
                attempt.error("upstream rejected the access token (401); refreshing it");
                attempt.finish(Outcome::TokenRefresh);
                call.trace.event("retry", json!({"reason":"token_refresh", "account":account.id}));
                refreshed = true;
                let rejected = credentials.access_token.expose().to_string();
                credentials = self.credentials(account, client, Some(&rejected)).await?;
                continue;
            }
            return Ok((response, dispatch, attempt, restore, compressed));
        }
    }

    /// Keeps the upstream's error message. A native client receives the upstream error body unchanged.
    fn rejected(
        &self,
        account: &Account,
        dispatch: super::routing::Dispatch,
        call: &Call<'_>,
        plan: &Plan,
        (status, headers, body): (u16, HeaderMap, Value),
    ) -> Attempt {
        let native = plan.native;
        let failure = account.provider.classify(status, &headers, &body);
        let message =
            upstream_message(&body).unwrap_or_else(|| format!("{} returned HTTP {status}", account.provider.id()));
        let retry_after = failure.retry_after;
        let error = if let Some(error) = denial(account.provider.as_ref(), &failure, status, &body, call.source) {
            error
        } else if native && body.is_object() {
            Error::Relayed { status: failure.status, message, body: Box::new(body), retry_after, headers: Vec::new() }
        } else {
            Error::Upstream { status: failure.status, message, retry_after }
        };
        self.failed(account, dispatch, call.model, &failure, error, keeps(call, plan))
    }

    /// An error event arrived before any output, so the client has received nothing yet.
    fn refused(
        &self,
        account: &Account,
        dispatch: super::routing::Dispatch,
        call: &Call<'_>,
        plan: &Plan,
        refusal: Refusal,
        tried: u32,
    ) -> Halt {
        if let Some(pause) = account.provider.asks_again(refusal.status, &refusal.headers, &refusal.body, tried) {
            return Halt::Again(pause);
        }
        // An in-stream error has headers only when the event carries them. The response's headers came with its HTTP 200.
        let failure = account.provider.classify(refusal.status, &refusal.headers, &refusal.body);
        let error = denial(account.provider.as_ref(), &failure, refusal.status, &refusal.body, call.source).unwrap_or(
            Error::Upstream { status: failure.status, message: refusal.message, retry_after: failure.retry_after },
        );
        // An expired token can surface inside an HTTP 200 stream. The account's next request refreshes it rather
        // than the account resting, unless the 401 is a policy denial that no refresh fixes. Reference: CLIProxyAPI
        // 0a9e8414, which redials the same account at once; proxi fails over instead.
        if refusal.status == 401 && failure.scope != Scope::Credentials && self.token_rejected(account, 401) {
            return Attempt::Next(error).into();
        }
        self.failed(account, dispatch, call.model, &failure, error, keeps(call, plan)).into()
    }

    /// Serves one client request. `session_key` is the request's [`session_identity`], which the caller has already
    /// recorded.
    pub(crate) async fn execute(
        self: &Arc<Self>,
        source: Format,
        headers: HeaderMap,
        mut body: Value,
        operation: Operation,
        session_key: Option<String>,
        trace: &Trace,
    ) -> Result<Response> {
        let requested_model = body["model"]
            .as_str()
            .filter(|model| !model.is_empty() && model.len() <= 256)
            .ok_or_else(|| Error::InvalidRequest("model must be a nonempty string of at most 256 bytes".into()))?;
        let (routed_model, thinking) = routed(requested_model);
        let model = self.route_model(&routed_model)?.1.to_string();
        if model.is_empty() {
            return Err(Error::InvalidRequest("model name is missing after the provider prefix".into()));
        }
        let stream = body["stream"].as_bool().unwrap_or(false);
        if operation != Operation::Generate && stream {
            return Err(Error::InvalidRequest("this operation does not support streaming".into()));
        }
        let binding = session_key.as_ref().map(|session| format!("{routed_model}:{session}"));
        let history_scope = session_key.clone().unwrap_or_default();
        let session = session_key.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let records_history = source == Format::Responses && operation == Operation::Generate;
        let compaction_trigger = records_history && crate::compaction::triggered(&body);
        if records_history {
            self.history.lock().map_err(|_| Error::Configuration("response history is unavailable".into()))?.resolve(
                &mut body,
                &history_scope,
                &routed_model,
            )?;
        }
        let capture = records_history.then(|| crate::history::Capture {
            history: self.history.clone(),
            scope: history_scope,
            model: routed_model.clone(),
            input: Arc::new(crate::history::input(&body).unwrap_or_default()),
        });
        if let (Some(binding), Some(parent)) = (&binding, review_parent(&headers)) {
            self.inherit(binding, &parent);
        }
        let writer = self.compacted_on(binding.as_deref(), &body).await;
        let candidates = self
            .select(&routed_model, binding.as_deref(), writer.as_deref(), operation, trace)
            .await
            .inspect_err(|error| tracing::warn!(model = %routed_model, "{error}"))?;
        let candidates =
            self.for_images(candidates, source == Format::Responses && formats::responses::requests_images(&body));
        let body = Arc::new(body);
        let call = Call {
            source,
            operation,
            headers: &headers,
            body: &body,
            model: &model,
            route: &routed_model,
            writer: writer.as_deref(),
            stream,
            compaction_trigger,
            session: &session,
            binding: binding.as_deref(),
            capture: capture.as_ref(),
            trace,
            alone: candidates.len() == 1,
        };
        let mut plans: Vec<Plan> = Vec::new();
        let mut last_error =
            Error::Upstream { status: 503, message: "no available accounts".into(), retry_after: None };
        let mut tries = Tries::default();
        let mut attempted = false;
        let mut tried = Vec::new();
        for (candidate_index, account) in candidates.into_iter().enumerate() {
            if !self.admits(&mut tries, &account, &model, trace) {
                continue;
            }
            let index = match plans.iter().position(|plan| plan.provider == account.provider.id()) {
                Some(index) => index,
                None => match Plan::new(account.provider.as_ref(), &call, thinking) {
                    Ok(plan) => {
                        plans.push(plan);
                        plans.len() - 1
                    }
                    // This provider cannot take the request, but another may. An upstream's error from an account
                    // already tried says more than this one, so it is the one kept.
                    Err(error) => {
                        tracing::info!(account = %account.id, "{error}; trying another account");
                        if !attempted {
                            last_error = error;
                        }
                        continue;
                    }
                },
            };
            if candidate_index > 0 && operation == Operation::Generate {
                self.reserve(binding.as_deref(), &account, trace);
            }
            attempted = true;
            tried.push(account.id.clone());
            let mut retried = false;
            loop {
                match self.attempt(&account, &plans[index], &call).await {
                    Ok(response) => return Ok(response),
                    // With no other account to fail over to, a server error gets one more try after a pause.
                    Err(Attempt::Next(error)) if call.alone && !retried && transient(error.status()) => {
                        tracing::info!(account = %account.id, model = %model, "trying the only account again");
                        trace.event("retry", json!({"reason":"server_error", "account":account.id}));
                        retried = true;
                        tokio::time::sleep(RETRY_ALONE_DELAY).await;
                    }
                    Err(Attempt::Next(error)) => {
                        trace.event("failover", json!({"account":account.id,"status":error.status(),"retry_after_seconds":error.retry_after().map(|d|d.as_secs())}));
                        last_error = error;
                        break;
                    }
                    Err(Attempt::Stop(error)) => return Err(error),
                }
            }
        }
        Err(self.pool_cooldown_error(last_error, &routed_model, writer.as_deref(), operation, &tried))
    }

    /// When every attempt ended in a rate limit and no account for the model is left uncooled, the client waits for
    /// the pool's soonest recovery, not for what the last upstream said. Reference: CLIProxyAPI 4da9f685
    /// annotatePoolCooldownTerminalError.
    pub(super) fn pool_cooldown_error(
        &self,
        error: Error,
        model: &str,
        writer: Option<&str>,
        operation: Operation,
        tried: &[String],
    ) -> Error {
        if matches!(error.status(), 502 | 503) {
            return self.pool_overload_error(error, model, writer, operation, tried);
        }
        if error.status() != 429 {
            return error;
        }
        let Some((wait, headers)) = self.pool_recovery(model, writer, operation) else { return error };
        let reset = super::routing::resets_in(wait);
        let retry_after = Duration::from_secs(wait.as_secs() + 1);
        match error {
            // A native client keeps the upstream's own error body, with the plan-limit headers alongside it.
            Error::Relayed { status, message, mut body, .. } => {
                if let Some(text) = body["error"]["message"].as_str() {
                    body["error"]["message"] = format!("{text}{reset}").into();
                }
                super::stream::fit_waits(&mut body, Some(wait));
                super::stream::fit_resets(&mut body, wait);
                Error::Relayed {
                    status,
                    message: format!("{message}{reset}"),
                    body,
                    retry_after: Some(retry_after),
                    headers,
                }
            }
            // The pool's headers speak for its soonest recovery. Without any, the error keeps its own.
            Error::PlanLimit { message, headers: own, .. } => Error::PlanLimit {
                message: format!("{message}{reset}"),
                retry_after,
                headers: if headers.is_empty() { own } else { headers },
            },
            error if !headers.is_empty() => {
                Error::PlanLimit { message: format!("{error}{reset}"), retry_after, headers }
            }
            Error::Upstream { status, message, .. } => {
                Error::Upstream { status, message: format!("{message}{reset}"), retry_after: Some(retry_after) }
            }
            error => error,
        }
    }

    /// A request that asks for image generation itself goes to the accounts whose settings allow it, when any can
    /// take it. The others are passed over for it, not cooled down, and with no other account left they serve it
    /// without the tool. Reference: CLIProxyAPI a44702ef, which filters image-disabled credentials at selection.
    pub(super) fn for_images(&self, candidates: Vec<Arc<Account>>, requested: bool) -> Vec<Arc<Account>> {
        let config = self.config();
        let off = |account: &Arc<Account>| {
            config.account(&account.id).image_generation == crate::config::ImageGeneration::Off
        };
        if !requested || candidates.iter().all(off) {
            return candidates;
        }
        candidates.into_iter().filter(|account| !off(account)).collect()
    }

    /// An overloaded upstream's Retry-After speaks only for the account that answered. When an account the request
    /// has not been to can take it now, the client should not wait at all; when every account is cooling, it waits
    /// for the soonest recovery. Reference: CLIProxyAPI df35c451 annotatePoolCooldownTerminalErrorWithAttempted.
    fn pool_overload_error(
        &self,
        error: Error,
        model: &str,
        writer: Option<&str>,
        operation: Operation,
        tried: &[String],
    ) -> Error {
        let (wait, summary) = match self.pool_state(model, writer, operation, tried) {
            PoolState::Open => (None, String::new()),
            PoolState::Recovers(wait, _, summary) => (Some(wait), summary),
            PoolState::Retried | PoolState::Stuck => return error,
        };
        if error.retry_after().is_none() && summary.is_empty() {
            return error;
        }
        let retry_after = wait.map(|wait| Duration::from_secs(wait.as_secs() + 1));
        match error {
            Error::Upstream { status, message, .. } => {
                Error::Upstream { status, message: format!("{message}{summary}"), retry_after }
            }
            // The relayed body can name the same stale wait. Reference: CLIProxyAPI 187dc5e6.
            Error::Relayed { status, message, mut body, headers, .. } => {
                super::stream::fit_waits(&mut body, wait);
                super::stream::append_blocking_summary(&mut body, &summary);
                Error::Relayed { status, message: format!("{message}{summary}"), body, retry_after, headers }
            }
            error => error,
        }
    }

    /// One account's turn at a request, which asks it again after an answer that usually passes in a moment.
    async fn attempt(
        self: &Arc<Self>,
        account: &Arc<Account>,
        plan: &Plan,
        call: &Call<'_>,
    ) -> std::result::Result<Response, Attempt> {
        let mut tried = 0;
        loop {
            match self.ask(account, plan, call, tried).await {
                Ok(response) => return Ok(response),
                Err(Halt::Over(attempt)) => return Err(attempt),
                Err(Halt::Again(pause)) => {
                    call.trace.event("retry", json!({"reason":"not_found", "account":account.id}));
                    tokio::time::sleep(pause).await;
                    tried += 1;
                }
            }
        }
    }

    /// Sends the request, then relays, collects, or translates the answer.
    async fn ask(
        self: &Arc<Self>,
        account: &Arc<Account>,
        plan: &Plan,
        call: &Call<'_>,
        tried: u32,
    ) -> std::result::Result<Response, Halt> {
        let provider = account.provider.as_ref();
        if let Some(value) = provider.local_response(plan.operation, &plan.body, &plan.model)? {
            return Ok(Json(value).into_response());
        }
        let busy = self.busy(account);
        let client = self.clients.get(provider.http_profile());
        let mut repaired = None;
        let mut compress = true;
        let (response, dispatch, attempt, restore) = loop {
            let body = repaired.as_ref().unwrap_or(plan.body.as_ref());
            let (response, dispatch, attempt, restore, compressed) =
                self.send(account, client, plan, body, call, compress).await?;
            self.observe(account, provider.usage_from_headers(response.headers()));
            if response.status().is_success() {
                break (response, dispatch, attempt, restore);
            }
            let (rejection, refused_encoding) = rejection(response, compressed.then_some(provider), &attempt).await?;
            attempt.value(plan.target, &rejection.2);
            // Reference: CLIProxyAPI 57bf1812, doClaudeUpstreamRequest, which resends a refused encoding once as is.
            if refused_encoding {
                tracing::info!(account = %account.id, "upstream refused the compressed request; retrying uncompressed");
                compress = false;
                attempt.error(rejected_message(provider.id(), &rejection));
                attempt.finish(Outcome::Repair);
                call.trace.event("retry", json!({"reason":"uncompressed", "account":account.id}));
                continue;
            }
            if let Some(pause) = provider.asks_again(rejection.0, &rejection.1, &rejection.2, tried) {
                attempt.error(rejected_message(provider.id(), &rejection));
                attempt.finish(Outcome::Repair);
                return Err(Halt::Again(pause));
            }
            if repaired.is_none()
                && let Some(body) = provider.repair(rejection.0, &rejection.2, &plan.body)
            {
                tracing::info!(account = %account.id, "upstream refused part of the request; retrying without it");
                repaired = Some(body);
                attempt.error(rejected_message(provider.id(), &rejection));
                attempt.finish(Outcome::Repair);
                call.trace.event("retry", json!({"reason":"repair", "account":account.id}));
                continue;
            }
            attempt.error(rejected_message(provider.id(), &rejection));
            attempt.finish(Outcome::Rejected);
            return Err(self.rejected(account, dispatch, call, plan, rejection).into());
        };
        if !streams(plan.operation) {
            let mut value = json_body(response).await?;
            if let Some(restore) = &restore {
                restore(&mut value);
            }
            attempt.value(plan.target, &value);
            let value = match provider.output(plan.requested, value, &plan.model, call.body) {
                Ok(value) => value,
                Err(error @ Error::Upstream { .. }) => {
                    attempt.error(&error);
                    attempt.finish(Outcome::UpstreamError);
                    let failure = Failure::from_status(error.status(), &HeaderMap::new());
                    return Err(self.failed(account, dispatch, call.model, &failure, error, keeps(call, plan)).into());
                }
                Err(error) => {
                    attempt.error(&error);
                    attempt.finish(Outcome::UpstreamError);
                    return Err(Attempt::Stop(error).into());
                }
            };
            attempt.terminal(Outcome::Completed);
            self.succeeded(account, call.model, call.binding, dispatch);
            return Ok(respond(plan, call, value));
        }
        let is_sse = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            // Some subscription responses omit Content-Type even after accepting a stream request.
            .map_or(plan.stream, |value| value.starts_with("text/event-stream"));
        if call.stream && !plan.separate_compaction && is_sse {
            let health = Health {
                gateway: self.clone(),
                account: account.clone(),
                model: call.model.into(),
                route: call.route.into(),
                writer: call.writer.map(String::from),
                alone: call.alone,
                dispatch,
            };
            let attempt = call.trace.enabled().then_some(attempt);
            let mut state = StreamState::new(response, plan, call.source, call.capture.cloned(), attempt, health, busy)
                .restoring(restore)
                .filtering(codex_client(call.headers));
            if let Some(refusal) = state.bootstrap().await {
                return Err(self.refused(account, dispatch, call, plan, refusal, tried));
            }
            self.succeeded(account, call.model, call.binding, dispatch);
            return Ok(state.into_response());
        }
        // Why the upstream stopped, for a compaction summary.
        let ending;
        let (value, attempt, outcome) = if is_sse {
            match collect(response, plan, call.source, attempt, restore).await? {
                Collected::Done { value, attempt, outcome, stop } => {
                    ending = stop;
                    (value, attempt, outcome)
                }
                Collected::Refused(refusal) => return Err(self.refused(account, dispatch, call, plan, refusal, tried)),
                Collected::Failed(refusal) => {
                    return Err(
                        Attempt::Stop(self.failed_late(account, dispatch, call.model, refusal, call.alone)).into()
                    );
                }
            }
        } else {
            let mut value = json_body(response).await?;
            if let Some(restore) = &restore {
                restore(&mut value);
            }
            formats::mark_failure(plan.target, &mut value);
            attempt.value(plan.target, &value);
            let events = if plan.target == Upstream::Chat {
                formats::chat::full_for_request(&value, &plan.request)
            } else {
                formats::full_to_events(plan.target, &value)
            };
            attempt.events(&events);
            if let Some((status, message)) = events.iter().find_map(|event| match event {
                Event::Error { status, message } => Some((*status, message.clone())),
                _ => None,
            }) {
                attempt.error(&message);
                attempt.finish(Outcome::UpstreamError);
                let body = if value["response"].is_object() { &value["response"] } else { &value };
                let refusal = Refusal {
                    status,
                    message,
                    body: json!({"error": body["error"]}),
                    headers: Box::new(super::stream::event_headers(&value)),
                };
                // A failed response with output stops here, as a stream would after its first output: the upstream
                // already did that work, and a server-side tool it ran would run again on another account.
                return Err(if produced(&value) || events.iter().any(is_output) {
                    Attempt::Stop(self.failed_late(account, dispatch, call.model, refusal, call.alone)).into()
                } else {
                    self.refused(account, dispatch, call, plan, refusal, tried)
                });
            }
            ending = if plan.requested == Operation::Compact {
                crate::compaction::check_ending(plan.target, &value)
            } else {
                Ok(())
            };
            let value = if plan.native {
                value
            } else {
                let mut aggregate = Aggregate::default();
                for event in &events {
                    aggregate.push(event);
                }
                formats::render_full(call.source, &aggregate, &plan.model, &plan.request)
            };
            // A translated reply can be a failed response, as when the context window is exceeded, which Codex
            // compacts on.
            let outcome = match value["status"].as_str() {
                Some("incomplete") => Outcome::Incomplete,
                Some("failed") => Outcome::UpstreamError,
                _ => Outcome::Completed,
            };
            (value, Some(attempt), outcome)
        };
        let value = match ending.and_then(|()| provider.output(plan.requested, value, &plan.model, call.body)) {
            Ok(value) => value,
            // The upstream finished the turn, but it holds no usable compaction summary. That says nothing against the
            // account, and another try would pay for the same work again. Reference: CLIProxyAPI ba140c4d, which does
            // this for Codex; proxi does it for every provider that compacts through a summary.
            Err(error) => {
                if let Some(attempt) = &attempt {
                    attempt.error(&error);
                    attempt.finish(Outcome::UpstreamError);
                }
                return Err(Attempt::Stop(error).into());
            }
        };
        if let Some(attempt) = &attempt {
            attempt.terminal(outcome);
        }
        self.succeeded(account, call.model, call.binding, dispatch);
        if let Some(capture) = call.capture.filter(|_| !plan.separate_compaction) {
            capture.save(&value);
        }
        Ok(respond(plan, call, value))
    }
}

/// The client's answer. A compaction trigger the provider answered with a separate compaction is streamed as one,
/// when the client asked for a stream.
fn respond(plan: &Plan, call: &Call<'_>, value: Value) -> Response {
    if call.stream && plan.separate_compaction {
        let model = call.body["model"].as_str().unwrap_or_default();
        return (
            [("content-type", "text/event-stream"), ("cache-control", "no-cache")],
            crate::compaction::stream(value, model),
        )
            .into_response();
    }
    Json(value).into_response()
}

/// The error a client reads for an account refusal the provider describes, such as a terms-of-service suspension.
/// It replaces the upstream body even for a native client, since that body can carry the appeal link's token.
fn denial(provider: &dyn Provider, failure: &Failure, status: u16, body: &Value, source: Format) -> Option<Error> {
    if failure.scope != Scope::Credentials {
        return None;
    }
    let denied = provider.denied(status, body)?;
    let body = formats::denial_body(
        source,
        denied.status,
        denied.code,
        denied.reason,
        &denied.message,
        denied.appeal_url.as_deref(),
    );
    Some(Error::Relayed {
        status: denied.status,
        message: denied.message,
        body: Box::new(body),
        retry_after: None,
        headers: Vec::new(),
    })
}

/// What a rejected attempt records: the upstream's message, or its status when the body has none.
fn rejected_message(provider: &str, (status, _, body): &(u16, HeaderMap, Value)) -> String {
    upstream_message(body).unwrap_or_else(|| format!("{provider} returned HTTP {status}"))
}

/// A non-JSON refusal may explain why compression failed. Only the provider sees that raw text.
async fn rejection(
    response: wreq::Response,
    encoded: Option<&dyn Provider>,
    attempt: &AttemptTrace,
) -> Result<((u16, HeaderMap, Value), bool)> {
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = read_body(response, MAX_ERROR_BODY).await.unwrap_or_default();
    if crate::providers::signature_block(status, &bytes) {
        attempt.error("error code: 1010");
        attempt.finish(Outcome::Rejected);
        return Err(Error::Upstream { status, message: "error code: 1010".into(), retry_after: None });
    }
    let parsed = serde_json::from_slice::<Value>(&bytes);
    let refused_encoding = encoded.is_some_and(|provider| match &parsed {
        Ok(body) => provider.refused_encoding(status, body),
        Err(_) => provider.refused_encoding(status, &Value::String(String::from_utf8_lossy(&bytes).into_owned())),
    });
    let mut body = parsed.unwrap_or(Value::Null);
    // An error can quote a token, as Google's appeal link does, and the body reaches clients and the request log.
    crate::error::redact_value(&mut body);
    Ok(((status, headers, body), refused_encoding))
}

/// A successful response's JSON body. A body that does not decode is the upstream's fault, so it is a bad gateway,
/// unlike invalid JSON from the client.
async fn json_body(response: wreq::Response) -> Result<Value> {
    serde_json::from_slice(&read_body(response, MAX_RESPONSE).await?).map_err(|error| Error::Upstream {
        status: 502,
        message: format!("upstream returned invalid JSON: {error}"),
        retry_after: None,
    })
}

/// Whether a complete response carries output, counting items such as server-side tool calls that the IR does not
/// model.
fn produced(value: &Value) -> bool {
    let response = if value["response"].is_object() { &value["response"] } else { value };
    ["output", "content"].iter().any(|field| response[*field].as_array().is_some_and(|items| !items.is_empty()))
}

/// Content the client would see, as opposed to stream bookkeeping.
fn is_output(event: &Event) -> bool {
    !matches!(event, Event::Usage(_) | Event::Finish(_) | Event::Error { .. })
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[test]
    fn antigravitys_cli_names_its_conversation_in_the_system_prompt() {
        const ID: &str = "3f2b8c1e-9a4d-4e6f-8b7a-1c2d3e4f5a6b";
        const OTHER: &str = "00000000-9a4d-4e6f-8b7a-1c2d3e4f5a6b";
        let prompt = |id: &str, artifacts: &str| {
            format!("App Data Directory: /home/me/.agy\nConversation ID: {id}\nArtifact Directory Path: {artifacts}\n")
        };
        let own = prompt(ID, &format!("/home/me/.agy/brain/{ID}"));
        let ask = |text: &str| json!({"systemInstruction":{"parts":[{"text":"Rules"},{"text":text}]}});
        let found = |text: &str| antigravity_conversation(&ask(text));
        assert_eq!(found(&own).as_deref(), Some(ID));
        assert_eq!(found(&prompt(&ID.to_uppercase(), &format!("C:\\agy\\brain\\{ID}\\"))).as_deref(), Some(ID));
        // An earlier group is a quote.
        let quoted = prompt(OTHER, &format!("/tmp/brain/{OTHER}"));
        assert_eq!(found(&format!("{quoted}{own}")).as_deref(), Some(ID));
        // Anything that does not agree with itself is ordinary text.
        assert_eq!(found(&prompt(ID, &format!("/home/me/.agy/brain/{OTHER}"))), None);
        assert_eq!(found(&prompt(ID, &format!("/home/me/.agy/notbrain/{ID}"))), None);
        assert_eq!(found(&prompt("one", "/home/me/.agy/brain/one")), None);
        assert_eq!(found(&own.replace("Conversation", &format!("{}Conversation", "\n".repeat(21)))), None);

        // It outranks a generic session header, but not a session the body names.
        let mut headers = HeaderMap::new();
        let unnamed = session_identity(&headers, &ask(&own));
        assert!(unnamed.is_some());
        headers.insert("x-session-id", "generic".parse().unwrap());
        assert_eq!(session_identity(&headers, &ask(&own)), unnamed);
        let mut body = ask(&own);
        body["sessionId"] = "named".into();
        assert_eq!(session_identity(&headers, &body), session_identity(&headers, &json!({})));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Settings;
    use crate::auth::{Secret, Store};
    use crate::observability::Caller;
    use crate::providers::Registry;

    fn fixture() -> (Arc<Gateway>, Arc<Account>, Plan, Trace, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("auth"));
        store
            .insert(
                "openai-api",
                Credentials { access_token: Secret::new("local-key"), ..Default::default() },
                Some("test"),
            )
            .unwrap();
        let gateway = Gateway::load(Registry::builtins(), store, Settings::default()).unwrap();
        let account = gateway.accounts().pop().unwrap();
        let trace = Trace::new(None, Caller::default(), "/v1/responses".into(), None);
        let headers = HeaderMap::new();
        let body = json!({"model":"gpt-5.4","input":"hello","stream":true});
        let body = Arc::new(body);
        let call = Call {
            source: Format::Responses,
            operation: Operation::Generate,
            headers: &headers,
            body: &body,
            model: "gpt-5.4",
            route: "gpt-5.4",
            writer: None,
            stream: true,
            compaction_trigger: false,
            session: "test",
            binding: None,
            capture: None,
            trace: &trace,
            alone: true,
        };
        let plan = Plan::new(account.provider.as_ref(), &call, None).unwrap();
        (gateway, account, plan, trace, dir)
    }

    fn silent() -> wreq::Response {
        let body = wreq::Body::wrap_stream(futures_util::stream::pending::<std::io::Result<axum::body::Bytes>>());
        axum::http::Response::builder().header("content-type", "text/event-stream").body(body).unwrap().into()
    }

    #[tokio::test]
    async fn a_plan_limit_error_gets_the_pool_wait_and_the_pool_headers() {
        let (gateway, account, _plan, _trace, _dir) = fixture();
        let own = vec![("x-own".to_string(), "1".to_string())];
        let limit =
            || Error::PlanLimit { message: "limit".into(), retry_after: Duration::from_secs(5), headers: own.clone() };
        let ask = || gateway.pool_cooldown_error(limit(), "gpt-5.4", None, Operation::Generate, &[]);

        // The pool's recovery carries no headers, so the error keeps its own and gains the wait.
        let mut failure = Failure::account(429, Some(Duration::from_secs(600)));
        gateway.cool_down(&account, gateway.dispatch(account.login()), "", &failure);
        let Error::PlanLimit { message, retry_after, headers } = ask() else { panic!("not a plan limit") };
        assert!(message.starts_with("limit (resets in "), "{message}");
        assert!((600..=602).contains(&retry_after.as_secs()), "{retry_after:?}");
        assert_eq!(headers, own);

        // When the cooldown that ends first has plan-limit headers, they speak for the wait.
        failure.plan_limit = vec![("x-pool".to_string(), "2".to_string())];
        gateway.cool_down(&account, gateway.dispatch(account.login()), "", &failure);
        let Error::PlanLimit { headers, .. } = ask() else { panic!("not a plan limit") };
        assert_eq!(headers, [("x-pool".to_string(), "2".to_string())]);
    }

    #[tokio::test(start_paused = true)]
    async fn streaming_bootstrap_refuses_a_silent_upstream_before_committing_output() {
        let (gateway, account, plan, trace, _dir) = fixture();
        let attempt = trace.attempt(&account, &plan.model, &plan.body);
        let busy = gateway.busy(&account);
        let dispatch = gateway.dispatch(account.login());
        let (model, route) = (plan.model.clone(), plan.model.clone());
        let health = Health { gateway, account, model, route, writer: None, alone: true, dispatch };
        let mut state = StreamState::new(silent(), &plan, Format::Responses, None, Some(attempt), health, busy);
        let start = tokio::time::Instant::now();
        let refusal = tokio::time::timeout(Duration::from_secs(121), state.bootstrap()).await.unwrap().unwrap();
        assert_eq!(refusal.status, 504);
        assert!(refusal.message.contains("120 seconds"));
        assert_eq!(tokio::time::Instant::now() - start, Duration::from_secs(120));
    }

    #[tokio::test(start_paused = true)]
    async fn buffered_collection_refuses_a_silent_upstream_before_committing_output() {
        let (_gateway, account, plan, trace, _dir) = fixture();
        let attempt = trace.attempt(&account, &plan.model, &plan.body);
        let start = tokio::time::Instant::now();
        let result =
            tokio::time::timeout(Duration::from_secs(121), collect(silent(), &plan, Format::Responses, attempt, None))
                .await
                .unwrap()
                .unwrap();
        let Collected::Refused(refusal) = result else { panic!("silent upstream must permit failover") };
        assert_eq!(refusal.status, 504);
        assert!(refusal.message.contains("120 seconds"));
        assert_eq!(tokio::time::Instant::now() - start, Duration::from_secs(120));
    }
}
