//! Local request evidence. SQLite writes run on one bounded worker queue.

mod evidence;
mod report;
mod storage;
pub use report::{
    Database, Filter, GroupBy, LogFilter, LogLine, RequestAttempt, RequestCursor, RequestDetail, RequestFilter,
    RequestPage, RequestSummary, device_names, since,
};
pub use storage::LogStore;

use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Instant;

use axum::body::{Body, Bytes};
use axum::http::HeaderMap;
use http_body::{Frame, SizeHint};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use self::evidence::{captured, digest};

use crate::ir::{Event, Upstream};
use crate::pricing::{Price, Service, Tokens};

/// How a request or an upstream attempt ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    InProgress,
    Completed,
    Incomplete,
    Upgraded,
    Error,
    UpstreamError,
    TransportError,
    ConnectError,
    Refused,
    Rejected,
    TokenRefresh,
    Repair,
    HttpFallback,
    Superseded,
    Interrupted,
    Cancelled,
    ClientDisconnected,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Incomplete => "incomplete",
            Self::Upgraded => "upgraded",
            Self::Error => "error",
            Self::UpstreamError => "upstream_error",
            Self::TransportError => "transport_error",
            Self::ConnectError => "connect_error",
            Self::Refused => "refused",
            Self::Rejected => "rejected",
            Self::TokenRefresh => "token_refresh",
            Self::Repair => "repair",
            Self::HttpFallback => "http_fallback",
            Self::Superseded => "superseded",
            Self::Interrupted => "interrupted",
            Self::Cancelled => "cancelled",
            Self::ClientDisconnected => "client_disconnected",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Caller {
    pub peer_ip: Option<IpAddr>,
    pub client_ip: Option<IpAddr>,
    pub ip_source: String,
    pub client: String,
    pub user_agent: Option<String>,
    /// The tailnet login that `tailscale serve` reports. Read only from a trusted proxy.
    pub tailscale_user: Option<String>,
}

impl Caller {
    pub fn new(peer: Option<SocketAddr>, headers: &HeaderMap, trusted: &[ipnet::IpNet]) -> Self {
        let canonical = |ip: IpAddr| match ip {
            IpAddr::V6(ip) => ip.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(ip)),
            ip => ip,
        };
        let peer_ip = peer.map(|peer| canonical(peer.ip()));
        let is_trusted = |ip: IpAddr| trusted.iter().any(|net| net.contains(&ip));
        let mut client_ip = peer_ip;
        let mut ip_source = "peer";
        let mut tailscale_user = None;
        if peer_ip.is_some_and(is_trusted) {
            tailscale_user = header_text(headers, "tailscale-user-login");
            let mut chain = Vec::new();
            let mut valid = true;
            let mut bytes = 0;
            for header in headers.get_all("x-forwarded-for") {
                bytes += header.as_bytes().len();
                match header.to_str() {
                    Ok(value) if bytes <= 4096 => {
                        for part in value.split(',') {
                            match part.trim().parse::<IpAddr>() {
                                Ok(ip) if chain.len() < 32 => chain.push(canonical(ip)),
                                _ => valid = false,
                            }
                        }
                    }
                    _ => valid = false,
                }
            }
            if !valid {
                // Nobody knows who called. Taking the proxy's own address would make a caller behind a proxy on this
                // machine look local, and a local caller needs no key.
                client_ip = None;
                ip_source = "unknown";
            } else {
                for ip in chain.into_iter().rev() {
                    if !client_ip.is_some_and(is_trusted) {
                        break;
                    }
                    client_ip = Some(ip);
                    ip_source = "x-forwarded-for";
                }
            }
        }
        Self {
            peer_ip,
            client_ip,
            ip_source: if peer_ip.is_none() { "unknown" } else { ip_source }.into(),
            client: "anonymous".into(),
            user_agent: header_text(headers, "user-agent"),
            tailscale_user,
        }
    }
}

/// How much of the previous prompt, for the same session, account, and model, this one repeats.
/// Prompt caches only reuse an unchanged prefix, so `changed` names where a cache could stop matching.
#[derive(Clone, Debug, Serialize)]
pub struct Prefix {
    pub segments: usize,
    pub previous: usize,
    pub reused: usize,
    pub changed: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct AttemptRecord {
    pub number: usize,
    pub provider: String,
    pub account: String,
    pub model: String,
    pub billing: String,
    pub started_at: i64,
    pub duration_ms: Option<u64>,
    pub first_output_ms: Option<u64>,
    pub status: Option<u16>,
    pub outcome: Outcome,
    /// Why the attempt failed, as the upstream or proxi said it. Never request or response content.
    pub error: Option<String>,
    pub upstream_request_id: Option<String>,
    pub upstream_response_id: Option<String>,
    pub reported_model: Option<String>,
    #[serde(flatten)]
    pub service: Service,
    pub tokens: Tokens,
    pub price: Option<Price>,
    pub estimated_usd: Option<f64>,
    pub prefix: Option<Prefix>,
    pub request: Value,
    pub response: Option<Value>,
    #[serde(skip)]
    start: Instant,
}

impl AttemptRecord {
    /// Returns false when the attempt had already ended.
    fn close(&mut self, outcome: Outcome) -> bool {
        if self.duration_ms.is_some() {
            return false;
        }
        self.duration_ms = Some(millis(self.start));
        self.outcome = outcome;
        self.estimated_usd = self.price.as_ref().and_then(|price| price.estimate(&self.tokens, &self.service));
        true
    }
}

/// One request. Attempts are stored in their own table.
#[derive(Clone, Serialize)]
pub struct Record {
    pub id: String,
    pub parent_id: Option<String>,
    pub started_at: i64,
    pub duration_ms: Option<u64>,
    pub first_output_ms: Option<u64>,
    pub caller: Caller,
    pub path: String,
    pub transport: String,
    pub operation: Option<String>,
    pub session_id: Option<String>,
    pub requested_model: Option<String>,
    pub stream: bool,
    pub status: Option<u16>,
    pub outcome: Outcome,
    pub upstream_outcome: Option<Outcome>,
    pub input: Option<Value>,
    #[serde(skip)]
    pub attempts: Vec<AttemptRecord>,
    pub events: Vec<Value>,
}

struct Inner {
    record: Mutex<Record>,
    start: Instant,
    store: Option<LogStore>,
}

/// A request in progress. It is written when its body is read and again when it ends.
#[derive(Clone)]
pub struct Trace(Arc<Inner>);

impl Trace {
    pub fn new(store: Option<LogStore>, caller: Caller, path: String, parent_id: Option<String>) -> Self {
        Self(Arc::new(Inner {
            start: Instant::now(),
            store,
            record: Mutex::new(Record {
                id: uuid::Uuid::new_v4().to_string(),
                parent_id,
                started_at: chrono::Utc::now().timestamp_millis(),
                duration_ms: None,
                first_output_ms: None,
                caller,
                path,
                transport: "http".into(),
                operation: None,
                session_id: None,
                requested_model: None,
                stream: false,
                status: None,
                outcome: Outcome::InProgress,
                upstream_outcome: None,
                input: None,
                attempts: vec![],
                events: vec![],
            }),
        }))
    }

    pub fn id(&self) -> String {
        self.read(|record| record.id.clone())
    }

    pub fn enabled(&self) -> bool {
        self.0.store.is_some()
    }

    pub fn child(&self) -> Self {
        let (caller, path, id) = self.read(|r| (r.caller.clone(), r.path.clone(), r.id.clone()));
        let trace = Self::new(self.0.store.clone(), caller, path, Some(id));
        trace.edit(|record| {
            record.transport = "websocket".into();
            record.status = Some(200);
        });
        trace
    }

    fn read<T>(&self, read: impl FnOnce(&Record) -> T) -> T {
        read(&self.0.record.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    pub(crate) fn edit<T>(&self, edit: impl FnOnce(&mut Record) -> T) -> T {
        edit(&mut self.0.record.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    fn save(&self) {
        if let Some(store) = &self.0.store {
            store.record(self.read(Record::clone));
        }
    }

    /// Records the client's request and writes the record as in progress.
    pub fn request(&self, body: &Value, operation: crate::providers::Operation, session: Option<String>) {
        let input = self.enabled().then(|| self.evidence(body).0);
        self.edit(|record| {
            record.operation =
                Some(if body["generate"] == false { "Prewarm".into() } else { format!("{operation:?}") });
            record.requested_model = body["model"].as_str().map(|s| bounded(s, 256));
            record.session_id = session;
            record.stream = body["stream"] == true;
            record.input = input;
        });
        self.save();
    }

    pub fn event(&self, kind: &str, data: Value) {
        if self.enabled() {
            let added = self.edit(|record| {
                if record.events.len() < 128 {
                    record.events.push(json!({"kind": kind, "elapsed_ms": millis(self.0.start), "data": data}));
                    true
                } else {
                    false
                }
            });
            if added {
                self.save();
            }
        }
    }

    /// Hashes and sizes of the prompt fields, without their text, and the segments of the cacheable prefix.
    fn evidence(&self, body: &Value) -> (Value, Vec<(String, u64)>) {
        let (mut fields, segments) = digest(body);
        if self.0.store.as_ref().is_some_and(LogStore::capture_content) {
            fields.insert("content".into(), captured(body));
        }
        (Value::Object(fields), segments)
    }

    pub fn attempt(&self, account: &crate::auth::Account, model: &str, body: &Value) -> AttemptTrace {
        let store = self.0.store.as_ref();
        let price = store.and_then(|store| store.price(account.provider.id(), model));
        let (request, prefix) = match store {
            Some(store) => {
                let (request, segments) = self.evidence(body);
                let session = self.read(|record| record.session_id.clone());
                let prefix =
                    session.and_then(|session| store.prefix(format!("{}:{model}:{session}", account.id), segments));
                (request, prefix)
            }
            None => (Value::Null, None),
        };
        let index = self.edit(|record| {
            record.attempts.push(AttemptRecord {
                number: record.attempts.len() + 1,
                provider: account.provider.id().into(),
                account: account.id.clone(),
                model: model.into(),
                billing: if account.provider.kind() == crate::providers::Kind::ApiKey {
                    "api_estimate"
                } else {
                    "subscription_equivalent"
                }
                .into(),
                started_at: chrono::Utc::now().timestamp_millis(),
                duration_ms: None,
                first_output_ms: None,
                status: None,
                outcome: Outcome::InProgress,
                error: None,
                upstream_request_id: None,
                upstream_response_id: None,
                reported_model: None,
                service: Service::requested(body),
                tokens: Tokens::default(),
                price,
                estimated_usd: None,
                prefix,
                request,
                response: None,
                start: Instant::now(),
            });
            record.attempts.len() - 1
        });
        self.save();
        AttemptTrace { trace: self.clone(), index }
    }

    /// Ends the request once. Attempts still open are interrupted.
    pub fn finish(&self, outcome: Outcome) {
        let finished = self.edit(|record| {
            if record.duration_ms.is_some() {
                return false;
            }
            record.duration_ms = Some(millis(self.0.start));
            record.outcome = outcome;
            for attempt in &mut record.attempts {
                attempt.close(Outcome::Interrupted);
            }
            true
        });
        if finished {
            self.save();
        }
    }

    pub fn body_finished(&self) {
        let outcome = self.read(|record| match record.status {
            Some(101) => Outcome::Upgraded,
            Some(status) if status >= 400 => Outcome::Error,
            _ => {
                record.upstream_outcome.unwrap_or(if record.stream { Outcome::Incomplete } else { Outcome::Completed })
            }
        });
        self.finish(outcome);
    }
}

/// One actual upstream dispatch, including token refresh and repair retries.
pub struct AttemptTrace {
    trace: Trace,
    index: usize,
}

impl AttemptTrace {
    fn edit<T>(&self, edit: impl FnOnce(&mut AttemptRecord) -> T) -> T {
        self.trace.edit(|record| edit(&mut record.attempts[self.index]))
    }

    pub fn headers(&self, status: u16, headers: &HeaderMap) {
        self.edit(|record| {
            record.status = Some(status);
            record.upstream_request_id =
                header_text(headers, "x-request-id").or_else(|| header_text(headers, "request-id"));
        });
        self.trace.save();
    }

    /// Notes why the attempt fails. The write that ends the attempt saves it.
    pub fn error(&self, message: impl std::fmt::Display) {
        let message = bounded(&message.to_string(), 1000);
        self.edit(|record| record.error = Some(message));
    }

    pub fn output(&self) {
        let start = self.trace.0.start;
        let first = self.trace.edit(|record| {
            record.first_output_ms.get_or_insert_with(|| millis(start));
            let attempt = &mut record.attempts[self.index];
            let first = attempt.first_output_ms.is_none();
            attempt.first_output_ms.get_or_insert_with(|| millis(attempt.start));
            first
        });
        if first {
            self.trace.save();
        }
    }

    pub fn events(&self, events: &[Event]) {
        if events.iter().any(|event| {
            matches!(event, Event::Text(s) | Event::Reasoning(s) if !s.is_empty())
                || matches!(event, Event::ToolStart { .. } | Event::ToolArgs { .. })
        }) {
            self.output();
        }
    }

    /// Reads usage, IDs, and the served model from an upstream body or event.
    pub fn value(&self, format: Upstream, value: &Value) {
        let Some(store) = &self.trace.0.store else { return };
        let response = if value["response"].is_object() {
            &value["response"]
        } else if value["message"].is_object() {
            &value["message"]
        } else {
            value
        };
        self.edit(|record| {
            record.tokens.observe(format, value);
            if let Some(id) = response["id"].as_str().or_else(|| response["responseId"].as_str()) {
                record.upstream_response_id = Some(bounded(id, 256));
            }
            if let Some(model) = response["model"].as_str().or_else(|| response["modelVersion"].as_str())
                && record.reported_model.as_deref() != Some(model)
            {
                record.reported_model = Some(bounded(model, 256));
                if model != record.model {
                    // A dated snapshot of the requested model keeps its price unless it has its own. Any other
                    // model needs its own price.
                    let exact = store.price(&record.provider, model);
                    if exact.is_some() || !is_snapshot(model, &record.model) {
                        record.price = exact;
                    }
                }
            }
            record.service.observe(response, value);
            if store.capture_content() {
                record.response = Some(captured(response));
            }
        });
    }

    pub fn finish(&self, outcome: Outcome) {
        if self.edit(|record| record.close(outcome)) {
            self.trace.save();
        }
    }

    /// Ends the attempt with the upstream's final answer, which the request's outcome follows.
    pub fn terminal(&self, outcome: Outcome) {
        let finished = self.trace.edit(|record| {
            if record.attempts[self.index].close(outcome) {
                record.upstream_outcome = Some(outcome);
                true
            } else {
                false
            }
        });
        if finished {
            self.trace.save();
        }
    }
}

impl Drop for AttemptTrace {
    fn drop(&mut self) {
        self.finish(Outcome::Interrupted);
    }
}

/// Records body completion and cancellation without buffering or changing response frames.
pub(crate) struct LoggedBody {
    pub body: Body,
    pub trace: Trace,
    pub span: tracing::Span,
    pub ended: bool,
}

impl http_body::Body for LoggedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let span = self.span.clone();
        let _entered = span.enter();
        let frame = Pin::new(&mut self.body).poll_frame(cx);
        match &frame {
            Poll::Ready(None) => {
                self.ended = true;
                self.trace.body_finished();
            }
            Poll::Ready(Some(Err(_))) => {
                self.ended = true;
                self.trace.finish(Outcome::TransportError);
            }
            Poll::Ready(Some(Ok(frame))) if self.body.is_end_stream() || frame.is_trailers() => {
                self.ended = true;
                self.trace.body_finished();
            }
            _ => {}
        }
        frame
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
    fn is_end_stream(&self) -> bool {
        self.ended
    }
}

impl Drop for LoggedBody {
    fn drop(&mut self) {
        if !self.ended {
            self.trace.finish(Outcome::ClientDisconnected);
        }
    }
}

pub(crate) struct RequestGuard(pub Option<Trace>);
impl Drop for RequestGuard {
    fn drop(&mut self) {
        if let Some(trace) = &self.0 {
            trace.finish(Outcome::Cancelled);
        }
    }
}

pub(crate) fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(|s| bounded(s, 512))
}

fn millis(start: Instant) -> u64 {
    start.elapsed().as_millis().min(u64::MAX as u128) as u64
}

fn bounded(text: &str, limit: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(limit).collect()
}

/// Whether `reported` is `requested` with a date suffix, such as `gpt-5.4-2026-03-05`.
fn is_snapshot(reported: &str, requested: &str) -> bool {
    reported
        .strip_prefix(requested)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|date| !date.is_empty() && date.bytes().all(|b| b.is_ascii_digit() || b == b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_keep_the_requested_price_but_other_models_do_not() {
        assert!(is_snapshot("gpt-5.4-2026-03-05", "gpt-5.4"));
        assert!(!is_snapshot("gpt-5.4-mini", "gpt-5.4"));
        assert!(!is_snapshot("gpt-5.4", "gpt-5.4"));
    }
}
