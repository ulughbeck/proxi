//! Upstream SSE responses. A streaming client and a collected response read them through the same [`Reader`], so the
//! rule that decides when an upstream error can still go to another account exists once.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use futures_util::{Stream, StreamExt};
use serde_json::{Value, json};

use super::attempt::Plan;
use super::routing::Busy;
use super::{Gateway, MAX_RESPONSE};
use crate::auth::Account;
use crate::formats::{self, End, StreamParser, StreamRenderer};
use crate::ir::{Aggregate, Event, Format, Upstream};
use crate::observability::{AttemptTrace, Outcome};
use crate::providers::Operation;
use crate::sse::{SseDecoder, SseEvent};
use crate::{Error, Result};

const MAX_FRAME: usize = 32 * 1024 * 1024;
/// Stream output is held at most this long, or for this many upstream events and bytes, while waiting for the first
/// content. Reference: CLIProxyAPI codexBootstrapMaxBufferedBytes.
pub(super) const BOOTSTRAP_WAIT: Duration = Duration::from_secs(10);
pub(super) const BOOTSTRAP_EVENTS: usize = 32;
pub(super) const BOOTSTRAP_BYTES: usize = 1024 * 1024;
/// An upstream that accepted a request sends its first event at once, before any generating. One silent this long
/// has stalled, and since the client has seen nothing, another account can take the request.
pub(super) const STALL_WAIT: Duration = Duration::from_secs(120);

type UpstreamStream = Pin<Box<dyn Stream<Item = std::result::Result<Bytes, wreq::Error>> + Send>>;

/// The upstream failed before any output, so another account can still take the request.
pub(super) struct Refusal {
    pub(super) status: u16,
    pub(super) message: String,
    /// The error event, shaped as an error response body, for the provider's classification.
    pub(super) body: Value,
    /// The headers the event carries for the response it stands for, such as the time to wait.
    pub(super) headers: Box<HeaderMap>,
}

impl Refusal {
    pub(super) fn disconnected(message: &str) -> Self {
        Self { status: 502, message: message.into(), body: Value::Null, headers: Box::default() }
    }

    pub(super) fn stalled() -> Self {
        let message = format!("upstream sent nothing for {} seconds after accepting the request", STALL_WAIT.as_secs());
        Self { status: 504, message, body: Value::Null, headers: Box::default() }
    }
}

/// An error event as an error response body: `{"error": {...}}`, where a Responses failure nests it in `response` and
/// a WebSocket error frame in `body`.
pub(crate) fn event_error_value(value: &Value) -> Value {
    if value["error"].is_object() {
        value.clone()
    } else if let Some(error) =
        [&value["response"]["error"], &value["body"]["error"]].into_iter().find(|e| e.is_object())
    {
        json!({"error": error})
    } else if matches!(value["type"].as_str(), Some("error" | "response.failed"))
        && (value["code"].is_string() || value["error_type"].is_string())
    {
        // Codex can name the error, and when it resets, in the event itself. Reference: CLIProxyAPI 4b6f627d,
        // codexTerminalTopLevelErrorBody.
        let mut error = value.clone();
        error.as_object_mut().expect("error event").remove("type");
        json!({"error": error})
    } else {
        Value::Null
    }
}

pub(super) fn append_blocking_summary(body: &mut Value, summary: &str) {
    if summary.is_empty() {
        return;
    }
    for path in ["/error/message", "/body/error/message", "/response/error/message", "/message"] {
        if let Some(Value::String(message)) = body.pointer_mut(path) {
            message.push_str(summary);
            break;
        }
    }
}

/// The headers an error event carries, as an HTTP error would have them. Codex nests them with the error as well as
/// at the top, as in `{"type":"error","error":{"headers":{"retry-after":"326"}}}`. The outermost value of a name
/// wins, even when it is blank. Reference: CLIProxyAPI deacbf21 parseCodexWebsocketErrorHeaders.
pub(crate) fn event_headers(value: &Value) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let mut seen = std::collections::HashSet::new();
    let places = [
        &value["headers"],
        &value["body"]["headers"],
        &value["error"]["headers"],
        &value["body"]["error"]["headers"],
        &value["response"]["error"]["headers"],
    ];
    for (name, header) in places.into_iter().filter_map(Value::as_object).flatten() {
        let Ok(name) = axum::http::HeaderName::try_from(name.trim()) else { continue };
        if !seen.insert(name.clone()) {
            continue;
        }
        let text = match header {
            Value::String(text) => text.trim().to_string(),
            Value::Number(_) | Value::Bool(_) => header.to_string(),
            _ => continue,
        };
        if let Ok(text) = axum::http::HeaderValue::try_from(text.as_str())
            && !text.is_empty()
        {
            headers.insert(name, text);
        }
    }
    headers
}

/// Moves the reset time a limit error states in its body to the pool's soonest recovery. Only numbers already there
/// change. Returns whether any did. Reference: CLIProxyAPI a0d7e29d, ReconcilePoolCooldownResetDoc.
pub(crate) fn fit_resets(value: &mut Value, wait: Duration) -> bool {
    let limit = |field: &str| {
        value[field].as_str().is_some_and(|code| {
            let code = code.trim().to_ascii_lowercase();
            matches!(code.as_str(), "usage_limit_reached" | "subscription_sharing_usage_limit_exceeded")
        })
    };
    let root = ["type", "error_type", "code"].into_iter().any(limit).then_some("");
    let seconds = wait.as_secs() + 1;
    let at = chrono::Utc::now().timestamp() + seconds as i64;
    let mut fitted = false;
    for path in ["/error", "/body/error", "/response/error"].into_iter().chain(root) {
        let Some(error) = value.pointer_mut(path) else { continue };
        for (field, reset) in [("resets_at", Value::from(at)), ("resets_in_seconds", Value::from(seconds))] {
            if let Some(stated) = error.get_mut(field).filter(|stated| stated.is_number()) {
                *stated = reset;
                fitted = true;
            }
        }
    }
    fitted
}

/// Replaces the waits an error event or body names, wherever [`event_headers`] would read them, with the pool's
/// decision: `None` drops them, because another account can take the request now. A header object left empty is
/// dropped. Returns whether the value named a wait. Reference: CLIProxyAPI 187dc5e6,
/// reconcileResponsesWebsocketErrorRetryAfterDoc.
pub(crate) fn fit_waits(value: &mut Value, wait: Option<Duration>) -> bool {
    let mut named = false;
    for path in ["/headers", "/body/headers", "/error/headers", "/body/error/headers", "/response/error/headers"] {
        let Some(headers) = value.pointer_mut(path).and_then(Value::as_object_mut) else { continue };
        let before = headers.len();
        headers
            .retain(|name, _| !matches!(name.trim().to_ascii_lowercase().as_str(), "retry-after" | "retry-after-ms"));
        if headers.len() == before {
            continue;
        }
        named = true;
        match wait {
            Some(wait) => drop(headers.insert("retry-after".into(), (wait.as_secs() + 1).to_string().into())),
            None if headers.is_empty() => {
                let (parent, _) = path.rsplit_once('/').expect("header path");
                if let Some(parent) = value.pointer_mut(parent).and_then(Value::as_object_mut) {
                    parent.remove("headers");
                }
            }
            None => {}
        }
    }
    named
}

/// Why an upstream stream ended before its final event.
enum Break {
    Disconnected(wreq::Error),
    Oversized,
    Invalid(Error),
    Unterminated,
}

impl Break {
    fn message(&self) -> String {
        match self {
            Self::Disconnected(_) => "upstream stream disconnected".into(),
            Self::Oversized => "upstream stream frame exceeds 32 MiB".into(),
            Self::Invalid(error) => error.to_string(),
            Self::Unterminated => "upstream stream ended without a terminal event".into(),
        }
    }
}

/// What one upstream event, or the stream's end, means for the attempt.
enum Step {
    /// An upstream event and the IR events it carries. `error` is one it reported after the commit, when the client
    /// may already have output, so the request is not tried elsewhere.
    Event { raw: SseEvent, events: Vec<Event>, end: Option<End>, error: Option<Refusal> },
    /// The upstream reported an error before the commit. The stream ends, and another account can take the request.
    Refused(Refusal),
    /// The stream ended before its final event.
    Broken(Break),
}

/// One upstream SSE response, decoded into IR events.
struct Reader {
    upstream: UpstreamStream,
    decoder: SseDecoder,
    parser: Box<dyn StreamParser>,
    target: Upstream,
    /// Every event's IR events are needed. Without this, events after the commit are relayed as they came, and only
    /// the final one is decoded, since it may be an error that routing should know about.
    decode_all: bool,
    /// Held events are released past the bootstrap bounds even when all of them are harmless. Only a streaming client
    /// waits on them.
    bounded: bool,
    /// The upstream has produced output, or done work such as a server-side tool call that another account would
    /// repeat. Before this, an upstream error can still become an HTTP error or fail over.
    committed: bool,
    /// Upstream events, and their bytes, held before the commit.
    held_events: usize,
    held_bytes: usize,
    /// Any of the body has arrived.
    received: bool,
    /// Gives each event back the names the client knows, after the provider renamed them in the request.
    restore: Option<crate::providers::Restore>,
    /// An event reported an error, so the attempt failed even if a normal final event follows.
    errored: bool,
    done: bool,
    attempt: Option<AttemptTrace>,
    /// Deferred terminal outcome for `collect`, so `provider.output` errors still mark the attempt failed.
    deferred_outcome: Option<Outcome>,
}

impl Reader {
    /// Waits for the first body chunk after the upstream accepted the request. No output has been committed yet.
    async fn first_chunk(
        &mut self,
        until: tokio::time::Instant,
    ) -> std::result::Result<Option<std::result::Result<Bytes, wreq::Error>>, Refusal> {
        match tokio::time::timeout_at(until, self.upstream.next()).await {
            Ok(chunk) => Ok(chunk),
            Err(_) => {
                self.done = true;
                let refusal = Refusal::stalled();
                self.note(&refusal.message);
                self.finish(Outcome::TransportError);
                Err(refusal)
            }
        }
    }

    fn new(
        response: wreq::Response,
        target: Upstream,
        decode_all: bool,
        bounded: bool,
        attempt: Option<AttemptTrace>,
        restore: Option<crate::providers::Restore>,
    ) -> Self {
        Self {
            upstream: Box::pin(response.bytes_stream()),
            decoder: SseDecoder::default(),
            parser: formats::parser(target),
            target,
            decode_all,
            bounded,
            committed: false,
            held_events: 0,
            held_bytes: 0,
            received: false,
            restore,
            errored: false,
            done: false,
            attempt,
            deferred_outcome: None,
        }
    }

    fn for_request(mut self, request: &crate::ir::Request) -> Self {
        if self.target == Upstream::Chat {
            self.parser = Box::new(formats::chat::Parser::for_request(request));
        }
        self
    }

    /// Decodes a chunk of the upstream body, or its end when `chunk` is `None`.
    fn receive(&mut self, chunk: Option<std::result::Result<Bytes, wreq::Error>>) -> Vec<Step> {
        let mut steps = Vec::new();
        match chunk {
            Some(Ok(chunk)) => {
                self.received |= !chunk.is_empty();
                let events = self.decoder.push(&chunk);
                if self.decoder.pending_len() > MAX_FRAME || events.iter().any(|event| event.data.len() > MAX_FRAME) {
                    steps.extend(self.broken(Break::Oversized));
                    return steps;
                }
                for event in events {
                    steps.extend(self.event(event));
                }
            }
            Some(Err(error)) => steps.extend(self.broken(Break::Disconnected(error))),
            None => {
                for event in self.decoder.finish() {
                    steps.extend(self.event(event));
                }
                if !self.done
                    && let Some(end) = self.parser.eof()
                {
                    self.committed = true;
                    self.terminal(end);
                    steps.push(Step::Event {
                        raw: SseEvent::default(),
                        events: Vec::new(),
                        end: Some(end),
                        error: None,
                    });
                } else {
                    steps.extend(self.broken(Break::Unterminated));
                }
            }
        }
        steps
    }

    fn event(&mut self, mut raw: SseEvent) -> Option<Step> {
        if self.done {
            return None;
        }
        let trimmed = raw.data.trim();
        let mut parsed = if trimmed.is_empty() || trimmed == "[DONE]" {
            None
        } else {
            serde_json::from_str::<Value>(&raw.data).ok()
        };
        if let Some(value) = parsed.as_mut() {
            let mut changed = match self.parser.normalize_value(raw.event.as_deref(), raw.data.len(), value) {
                Ok(changed) => changed,
                Err(error) => return self.broken(Break::Invalid(error)),
            };
            // Both the relayed event and what is decoded from it name tools as the client does.
            if let Some(restore) = &self.restore
                && restore(value)
            {
                changed = true;
            }
            if changed {
                raw.data = value.to_string();
            }
        } else {
            if let Err(error) = self.parser.normalize(&mut raw) {
                return self.broken(Break::Invalid(error));
            }
        }
        let end = match parsed.as_ref() {
            Some(value) => self.parser.end_value(raw.event.as_deref(), value),
            None => self.parser.end(&raw),
        };
        let events = if self.decode_all || !self.committed || end.is_some() {
            match parsed.as_ref() {
                Some(value) => self.parse_value(raw.event.as_deref(), value),
                None => self.parse(&raw),
            }
        } else {
            Vec::new()
        };
        if let Some(attempt) = &self.attempt {
            attempt.events(&events);
            // After the commit, only usage and the final event still change the attempt's record.
            if (!self.committed || end.is_some() || raw.data.contains("\"usage\""))
                && let Some(value) = parsed.as_ref()
            {
                attempt.value(self.target, value);
            }
        }
        let error = events.iter().find_map(|event| match event {
            Event::Error { status, message } => Some(Refusal {
                status: *status,
                message: message.clone(),
                body: parsed.as_ref().map_or(Value::Null, event_error_value),
                headers: Box::new(parsed.as_ref().map_or_else(HeaderMap::new, event_headers)),
            }),
            _ => None,
        });
        self.errored |= error.is_some();
        if let Some(refusal) = &error {
            self.note(&refusal.message);
        }
        if !self.committed {
            if let Some(refusal) = error {
                self.done = true;
                self.finish(Outcome::Refused);
                return Some(Step::Refused(refusal));
            }
            self.held_events += 1;
            self.held_bytes += raw.data.len();
            let holdable = match parsed.as_ref() {
                Some(value) => self.parser.holdable_value(raw.event.as_deref(), value),
                None => self.parser.holdable(&raw),
            };
            self.committed = end.is_some()
                || !holdable
                || self.bounded && (self.held_events > BOOTSTRAP_EVENTS || self.held_bytes > BOOTSTRAP_BYTES);
        }
        if let Some(end) = end {
            self.terminal(end);
        }
        Some(Step::Event { raw, events, end, error })
    }

    fn terminal(&mut self, end: End) {
        self.done = true;
        let outcome = match end {
            _ if self.errored => Outcome::UpstreamError,
            End::Failed => Outcome::UpstreamError,
            End::Incomplete => Outcome::Incomplete,
            End::Completed => Outcome::Completed,
        };
        if !self.bounded {
            self.deferred_outcome = Some(outcome);
        } else if let Some(attempt) = &self.attempt {
            attempt.terminal(outcome);
        }
    }

    /// Decodes one upstream event, adding a generic error when a failure event carries none the parser recognizes.
    fn parse(&mut self, event: &SseEvent) -> Vec<Event> {
        let mut events = Vec::new();
        self.parser.feed(event, &mut events);
        if self.parser.failed(event) && !events.iter().any(|event| matches!(event, Event::Error { .. })) {
            events.push(Event::Error { status: 502, message: "upstream generation failed".into() });
        }
        events
    }

    fn parse_value(&mut self, event: Option<&str>, value: &Value) -> Vec<Event> {
        let mut events = Vec::new();
        self.parser.feed_value(event, value, &mut events);
        if self.parser.failed_value(event, value) && !events.iter().any(|event| matches!(event, Event::Error { .. })) {
            events.push(Event::Error { status: 502, message: "upstream generation failed".into() });
        }
        events
    }

    /// The refusal for a break before the commit. A stream that closed after only empty events carries the parser's
    /// error body, so the provider can tell an empty answer from a dropped connection.
    fn refusal(&self, cause: &Break) -> Refusal {
        let mut refusal = Refusal::disconnected(&cause.message());
        if matches!(cause, Break::Unterminated)
            && let Some(body) = self.parser.empty_eof()
        {
            refusal.body = body;
        }
        refusal
    }

    fn broken(&mut self, cause: Break) -> Option<Step> {
        if self.done {
            return None;
        }
        self.done = true;
        self.note(&cause.message());
        if let Some(attempt) = &self.attempt {
            attempt.terminal(Outcome::UpstreamError);
        }
        Some(Step::Broken(cause))
    }

    fn finish(&self, outcome: Outcome) {
        if let Some(attempt) = &self.attempt {
            attempt.finish(outcome);
        }
    }

    /// Records why the attempt fails, for the log.
    fn note(&self, message: &str) {
        if let Some(attempt) = &self.attempt {
            attempt.error(message);
        }
    }
}

/// Where a stream reports an upstream error that arrives after the commit.
pub(super) struct Health {
    pub(super) gateway: Arc<Gateway>,
    pub(super) account: Arc<Account>,
    pub(super) model: String,
    /// The model as the client routed it, with its provider prefix, and the account the conversation is held to.
    pub(super) route: String,
    pub(super) writer: Option<String>,
    pub(super) alone: bool,
    pub(super) dispatch: super::routing::Dispatch,
}

/// An upstream stream relayed to a streaming client, rendered in the client's format unless it is native.
pub(super) struct StreamState {
    reader: Reader,
    renderer: Option<Box<dyn StreamRenderer>>,
    source: Format,
    pending: VecDeque<Bytes>,
    refused: Option<Refusal>,
    capture: Option<crate::history::Capture>,
    /// Set for a native Responses relay: whether the client is Codex, which decides what private Codex events it
    /// receives. See [`formats::responses::private_event`].
    codex_client: Option<bool>,
    sequence: formats::responses::Sequence,
    /// Taken by the first error after the commit, so one stream cools its account down once.
    health: Option<Health>,
    /// Counts the stream on its account until the client has it all or goes away.
    _busy: Busy,
}

impl StreamState {
    pub(super) fn new(
        response: wreq::Response,
        plan: &Plan,
        source: Format,
        capture: Option<crate::history::Capture>,
        attempt: Option<AttemptTrace>,
        health: Health,
        busy: Busy,
    ) -> Self {
        Self {
            // Chat's finish reason arrives before [DONE], and Gemini can split finishReason/usageMetadata across chunks
            // or omit finishReason on Antigravity tool calls, so both parsers must see every event.
            reader: Reader::new(
                response,
                plan.target,
                !plan.native || matches!(plan.target, Upstream::Chat | Upstream::Gemini),
                true,
                attempt,
                None,
            )
            .for_request(&plan.request),
            renderer: (!plan.native).then(|| formats::renderer(source, &plan.model, &plan.request)),
            source,
            pending: VecDeque::new(),
            refused: None,
            capture,
            codex_client: None,
            sequence: Default::default(),
            health: Some(health),
            _busy: busy,
        }
    }

    /// Gives each upstream event back the names the client knows. See [`crate::providers::PreparedRequest::restore`].
    pub(super) fn restoring(mut self, restore: Option<crate::providers::Restore>) -> Self {
        self.reader.restore = restore;
        self
    }

    /// Keeps the Codex backend's private events from a client that does not use them. `codex_client` is whether
    /// this one does.
    pub(super) fn filtering(mut self, codex_client: bool) -> Self {
        self.codex_client =
            (self.renderer.is_none() && self.reader.target == Upstream::Responses).then_some(codex_client);
        self
    }

    /// Whether a native event is one the client must not see.
    fn private(&self, raw: &SseEvent) -> bool {
        let Some(codex_client) = self.codex_client else { return false };
        if raw.event.as_deref().is_some_and(|kind| formats::responses::private_event(kind, codex_client)) {
            return true;
        }
        // Most events are text deltas, so the type is only read from events that could name a private one.
        ["codex.", "responsesapi.", "response.metadata", "response.subscription_usage"]
            .iter()
            .any(|name| raw.data.contains(name))
            && serde_json::from_str::<Value>(&raw.data).is_ok_and(|value| {
                value["type"].as_str().is_some_and(|kind| formats::responses::private_event(kind, codex_client))
            })
    }

    fn receive(&mut self, chunk: Option<std::result::Result<Bytes, wreq::Error>>) {
        for step in self.reader.receive(chunk) {
            match step {
                Step::Event { raw, events, end, error } => self.relay(raw, &events, end.is_some(), error),
                Step::Refused(refusal) => self.refused = Some(refusal),
                Step::Broken(cause) => self.fail(&cause.message(), self.reader.refusal(&cause)),
            }
        }
    }

    fn relay(&mut self, mut raw: SseEvent, events: &[Event], end: bool, error: Option<Refusal>) {
        let failed = error.is_some();
        if let Some(refusal) = error
            && let Some(health) = self.health.take()
        {
            let late =
                health.gateway.failed_late(&health.account, health.dispatch, &health.model, refusal, health.alone);
            // With every account cooling, the client waits for the pool's soonest recovery, not this account's.
            if self.codex_client.is_some()
                && late.status() == 429
                && let Some((wait, _)) =
                    health.gateway.pool_recovery(&health.route, health.writer.as_deref(), Operation::Generate)
                && let Ok(mut value) = serde_json::from_str::<Value>(&raw.data)
                && (fit_waits(&mut value, Some(wait)) | fit_resets(&mut value, wait))
            {
                raw.data = value.to_string();
            }
        }
        if let Some(renderer) = &mut self.renderer {
            let mut frames = Vec::new();
            for event in events {
                renderer.push(event, &mut frames);
            }
            if end && !failed {
                renderer.finish(&mut frames);
            }
            for frame in frames {
                if frame.event.as_deref() == Some("response.completed")
                    && let Some(capture) = &self.capture
                {
                    capture.event(&frame.data);
                }
                self.pending.push_back(Bytes::from(frame.to_sse()));
            }
        } else if self.private(&raw) {
            self.sequence.withhold(&serde_json::from_str(&raw.data).unwrap_or_default());
        } else if !raw.data.is_empty() {
            if self.sequence.has_gap()
                && let Ok(mut value) = serde_json::from_str::<Value>(&raw.data)
                && self.sequence.renumber(&mut value)
            {
                raw.data = value.to_string();
            }
            // An empty event marks a stream that ended at EOF, which has no final event of its own to relay.
            if end && let Some(capture) = &self.capture {
                capture.event(&raw.data);
            }
            self.pending.push_back(Bytes::from(crate::sse::frame(raw.event.as_deref(), &raw.data)));
        }
    }

    /// Ends the stream with an error. Before the commit, this is a refusal that another account can take. After it,
    /// routing is left as it is: unlike an error event, a dropped stream says little about the account.
    fn fail(&mut self, message: &str, refusal: Refusal) {
        if !self.reader.committed {
            self.refused = Some(refusal);
            return;
        }
        let body = formats::error_body(self.source, 502, message).to_string();
        let frame = if self.source == Format::Gemini {
            // google.golang.org/genai decodes a raw Google RPC error JSON frame rather than SSE `event: error`.
            // Reference: CLIProxyAPI 249ea68d.
            format!("{body}\n\n")
        } else {
            crate::sse::frame(Some("error"), &body)
        };
        self.pending.push_back(Bytes::from(frame));
    }

    /// Holds harmless events until the first one that is not, a terminal or error event, or a bound. Returns an
    /// error that arrived first.
    pub(super) async fn bootstrap(&mut self) -> Option<Refusal> {
        let stall_deadline = tokio::time::Instant::now() + STALL_WAIT;
        let mut hold_until = None;
        while !self.reader.committed
            && !self.reader.done
            && self.reader.held_bytes + self.reader.decoder.pending_len() <= BOOTSTRAP_BYTES
        {
            if !self.reader.received {
                match self.reader.first_chunk(stall_deadline).await {
                    Ok(chunk) => {
                        self.receive(chunk);
                        if self.reader.received {
                            hold_until = Some(tokio::time::Instant::now() + BOOTSTRAP_WAIT);
                        }
                    }
                    Err(refusal) => return Some(refusal),
                }
                continue;
            }
            let deadline = *hold_until.get_or_insert_with(|| tokio::time::Instant::now() + BOOTSTRAP_WAIT);
            match tokio::time::timeout_at(deadline, self.reader.upstream.next()).await {
                Ok(chunk) => self.receive(chunk),
                Err(_) => break,
            }
        }
        self.reader.committed = true;
        self.refused.take()
    }

    async fn next(&mut self) -> Option<Bytes> {
        loop {
            if let Some(frame) = self.pending.pop_front() {
                return Some(frame);
            }
            if self.reader.done {
                return None;
            }
            // No keepalives while the upstream is quiet: clients already wait out the same silences from the vendor,
            // and strict parsers such as the Go genai SDK reject SSE comments. Reference: CLIProxyAPI
            // defaultStreamingKeepAliveSeconds = 0 in sdk/api/handlers/handlers.go.
            let chunk = self.reader.upstream.next().await;
            self.receive(chunk);
        }
    }

    pub(super) fn into_response(self) -> Response {
        let stream = futures_util::stream::unfold(self, |mut state| async move {
            state.next().await.map(|frame| (Ok::<_, std::convert::Infallible>(frame), state))
        });
        (
            [("content-type", "text/event-stream"), ("cache-control", "no-cache"), ("x-accel-buffering", "no")],
            Body::from_stream(stream),
        )
            .into_response()
    }
}

fn too_large(message: &str) -> Error {
    Error::Upstream { status: 502, message: message.into(), retry_after: None }
}

pub(super) enum Collected {
    Done {
        value: Value,
        attempt: Option<AttemptTrace>,
        outcome: Outcome,
        /// Whether a compaction summary is refused for how the upstream ended it.
        stop: Result<()>,
    },
    /// The upstream failed before any output, so another account can take the request.
    Refused(Refusal),
    /// The upstream failed after output began.
    Failed(Refusal),
}

/// Reads a whole upstream stream into one response in the client's format. The client sees nothing until the end,
/// but once the upstream has produced output or started a server-side tool, the request is not replayed elsewhere,
/// as for a stream: that work would be repeated.
pub(super) async fn collect(
    response: wreq::Response,
    plan: &Plan,
    source: Format,
    attempt: AttemptTrace,
    restore: Option<crate::providers::Restore>,
) -> Result<Collected> {
    let mut reader = Reader::new(response, plan.target, true, false, Some(attempt), restore).for_request(&plan.request);
    let mut aggregate = Aggregate::default();
    let mut stop = Ok(());
    let mut total = 0usize;
    loop {
        let chunk = if reader.received {
            reader.upstream.next().await
        } else {
            match reader.first_chunk(tokio::time::Instant::now() + STALL_WAIT).await {
                Ok(chunk) => chunk,
                Err(refusal) => return Ok(Collected::Refused(refusal)),
            }
        };
        if let Some(Ok(chunk)) = &chunk {
            total = total.saturating_add(chunk.len());
            if total > MAX_RESPONSE {
                return Err(too_large("upstream response exceeds 64 MiB"));
            }
        }
        for step in reader.receive(chunk) {
            match step {
                Step::Event { raw, events, end, error } => {
                    if let Some(refusal) = error {
                        if let Some(attempt) = &reader.attempt {
                            attempt.terminal(Outcome::UpstreamError);
                        }
                        return Ok(Collected::Failed(refusal));
                    }
                    // Only Claude, of the upstreams that compact through a summary, can refuse one.
                    if plan.requested == crate::providers::Operation::Compact
                        && plan.target == Upstream::Claude
                        && let Ok(value) = serde_json::from_str::<Value>(&raw.data)
                        && value["type"] == "message_delta"
                    {
                        stop = crate::compaction::check_ending(plan.target, &value["delta"]);
                    }
                    for event in &events {
                        aggregate.push(event);
                    }
                    if end.is_none() {
                        continue;
                    }
                    // A native client gets the upstream's own final response, with fields the IR does not model.
                    let value = if plan.native
                        && let Some(finished) = reader.parser.response(&raw)
                    {
                        finished
                    } else {
                        formats::render_full(source, &aggregate, &plan.model, &plan.request)
                    };
                    return Ok(Collected::Done {
                        value,
                        attempt: reader.attempt.take(),
                        outcome: reader.deferred_outcome.unwrap_or(Outcome::Completed),
                        stop,
                    });
                }
                Step::Refused(refusal) => return Ok(Collected::Refused(refusal)),
                // As for a stream, any break before the commit leaves the request to another account.
                Step::Broken(cause) if !reader.committed => {
                    return Ok(Collected::Refused(reader.refusal(&cause)));
                }
                Step::Broken(cause) => {
                    let message = cause.message();
                    return match cause {
                        Break::Disconnected(error) => Err(Error::Transport(error)),
                        Break::Invalid(error) => Err(error),
                        Break::Oversized | Break::Unterminated => Err(too_large(&message)),
                    };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(body: wreq::Body) -> wreq::Response {
        axum::http::Response::builder().header("content-type", "text/event-stream").body(body).unwrap().into()
    }

    #[tokio::test(start_paused = true)]
    async fn an_accepted_upstream_silent_before_its_first_event_times_out() {
        // Fake time controls only the body stream, so connection setup cannot consume the timeout.
        let body = wreq::Body::wrap_stream(futures_util::stream::pending::<std::io::Result<Bytes>>());
        let mut reader = Reader::new(response(body), Upstream::Responses, true, false, None, None);
        let start = tokio::time::Instant::now();
        let refusal = reader.first_chunk(start + STALL_WAIT).await.err().unwrap();
        assert_eq!(tokio::time::Instant::now() - start, STALL_WAIT);
        assert_eq!(refusal.status, 504);
        assert!(refusal.message.contains("120 seconds"));
        assert!(reader.done && !reader.committed && !reader.received);
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_upstream_event_does_not_wait_for_the_stall_deadline() {
        let mut reader = Reader::new(response("data: hello\n\n".into()), Upstream::Responses, true, false, None, None);
        let start = tokio::time::Instant::now();
        let chunk = reader.first_chunk(start + STALL_WAIT).await.ok().flatten().unwrap().unwrap();
        assert_eq!(chunk, "data: hello\n\n");
        assert_eq!(tokio::time::Instant::now(), start);
        assert!(!reader.done);
    }

    #[tokio::test]
    async fn a_gemini_tool_call_does_not_turn_a_transport_error_into_clean_eof() {
        let chunks = vec![Ok(Bytes::from_static(b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"lookup\",\"args\":{}}}]}}]}\n\n")),
            Err(std::io::Error::other("disconnected"))];
        let body = wreq::Body::wrap_stream(futures_util::stream::iter(chunks));
        let mut reader = Reader::new(response(body), Upstream::Gemini, true, false, None, None);
        let chunk = reader.upstream.next().await;
        reader.receive(chunk);
        assert_eq!(reader.parser.eof(), Some(End::Completed));
        let chunk = reader.upstream.next().await;
        let steps = reader.receive(chunk);
        assert!(matches!(&steps[..], [Step::Broken(Break::Disconnected(_))]));
        let mut empty = Reader::new(response("".into()), Upstream::Gemini, true, false, None, None);
        assert!(matches!(&empty.receive(None)[..], [Step::Broken(Break::Unterminated)]));
    }

    #[tokio::test(start_paused = true)]
    async fn late_first_holdable_event_still_gets_full_bootstrap_window_for_failover() {
        let stream = futures_util::stream::unfold(0u8, |step| async move {
            match step {
                0 => {
                    tokio::time::sleep(Duration::from_secs(20)).await;
                    let created = b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\n";
                    Some((Ok::<_, std::io::Error>(Bytes::from_static(created)), 1))
                }
                1 => {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    let failed = b"data: {\"type\":\"error\",\"error\":{\"message\":\"overloaded\"}}\n\n";
                    Some((Ok::<_, std::io::Error>(Bytes::from_static(failed)), 2))
                }
                _ => None,
            }
        });
        let reader =
            Reader::new(response(wreq::Body::wrap_stream(stream)), Upstream::Responses, true, true, None, None);
        let mut state = StreamState {
            reader,
            renderer: None,
            source: Format::Responses,
            pending: VecDeque::new(),
            refused: None,
            capture: None,
            codex_client: None,
            sequence: Default::default(),
            health: None,
            _busy: super::super::Busy::inert(),
        };
        let refusal = state.bootstrap().await.expect("error 2s after late first event must still fail over");
        assert!(refusal.message.contains("overloaded"), "{}", refusal.message);
    }
}
