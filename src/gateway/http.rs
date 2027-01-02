//! The HTTP endpoints, client authentication, and request logging around them.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use futures_util::FutureExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tracing::Instrument;

use super::attempt::session_identity;
use super::{Gateway, MAX_BODY};
use crate::Error;
use crate::formats;
use crate::ir::Format;
use crate::observability::{Caller, Outcome, Trace};
use crate::providers::Operation;

impl Gateway {
    pub fn router(self: &Arc<Self>) -> Router {
        let api = Router::new()
            .route("/v1/models", get(models))
            .route("/v1/models/{*model}", get(model_detail))
            .route("/backend-api/codex/models", get(models))
            .route("/v1/chat/completions", post(chat))
            .route("/v1/responses", post(responses).get(super::websocket::upgrade))
            .route("/backend-api/codex/responses", post(responses).get(super::websocket::upgrade))
            .route("/v1/responses/compact", post(compact))
            .route("/v1/responses/input_tokens", post(response_tokens))
            .route("/backend-api/codex/responses/compact", post(compact))
            .route("/v1/alpha/search", post(search))
            .route("/backend-api/codex/alpha/search", post(search))
            .route("/v1/messages", post(messages))
            .route("/v1/messages/count_tokens", post(count_tokens))
            .route("/v1beta/models", get(gemini_models))
            .route("/v1beta/models/{*name}", post(gemini).get(gemini_model))
            .layer(DefaultBodyLimit::max(MAX_BODY))
            .layer(tower_http::decompression::RequestDecompressionLayer::new())
            .layer(middleware::from_fn_with_state(self.clone(), authenticate))
            .layer(middleware::from_fn_with_state(self.clone(), observe_request));
        Router::new()
            .merge(api)
            .merge(crate::management::router(self))
            .merge(crate::management::hub::router(self))
            .route("/", get(index))
            .route("/index.html", get(index))
            // The dashboard's tabs, which `web/index.js` tells apart by path.
            .route("/providers", get(index))
            .route("/logs", get(index))
            .route("/settings", get(index))
            .route("/style.css", get(style))
            .route("/index.js", get(script))
            .route("/healthz", get(|| async { Json(json!({"status":"ok"})) }))
            .with_state(self.clone())
    }
}

async fn index() -> Response {
    let mut response = Html(include_str!("../../web/index.html")).into_response();
    response.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    response.headers_mut().insert("content-security-policy", HeaderValue::from_static("default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"));
    response
}

async fn style() -> impl IntoResponse {
    ([("content-type", "text/css; charset=utf-8"), ("cache-control", "no-store")], include_str!("../../web/style.css"))
}

async fn script() -> impl IntoResponse {
    (
        [("content-type", "text/javascript; charset=utf-8"), ("cache-control", "no-store")],
        include_str!("../../web/index.js"),
    )
}

pub(crate) fn constant_time_equal(left: &[u8; 32], right: &[u8; 32]) -> bool {
    left.iter().zip(right.iter()).fold(0u8, |difference, (left, right)| difference | (left ^ right)) == 0
}

async fn observe_request(State(gateway): State<Arc<Gateway>>, mut request: Request<Body>, next: Next) -> Response {
    let peer = request.extensions().get::<axum::extract::ConnectInfo<std::net::SocketAddr>>().map(|info| info.0);
    let caller = Caller::new(peer, request.headers(), &gateway.config().observability.trusted_proxies);
    let path = request.uri().path().to_string();
    let trace = Trace::new(gateway.settings.logs.clone(), caller, path.clone(), None);
    let span = tracing::info_span!("request", request_id = %trace.id());
    request.extensions_mut().insert(trace.clone());
    let mut guard = crate::observability::RequestGuard(Some(trace.clone()));
    // A body no client of ours sends, such as one whose messages are not objects, can meet code that indexes it. The
    // client still gets an answer, where a panic would only close its connection.
    let answer = std::panic::AssertUnwindSafe(next.run(request).instrument(span.clone())).catch_unwind().await;
    let response = answer.unwrap_or_else(|_| {
        let message = "proxi could not handle this request, which may be malformed";
        let error = Error::Upstream { status: 500, message: message.into(), retry_after: None };
        error_response(source_format(&path), error)
    });
    trace.edit(|record| record.status = Some(response.status().as_u16()));
    let (mut parts, body) = response.into_parts();
    if let Ok(id) = HeaderValue::from_str(&trace.id()) {
        parts.headers.insert("x-proxi-request-id", id);
    }
    let upgraded = parts.status == StatusCode::SWITCHING_PROTOCOLS;
    let ended = upgraded || http_body::Body::is_end_stream(&body);
    if upgraded {
        trace.finish(Outcome::Upgraded);
    } else if ended {
        trace.body_finished();
    }
    guard.0.take();
    Response::from_parts(parts, Body::new(crate::observability::LoggedBody { body, trace, span, ended }))
}

pub(super) fn client_key(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .or_else(|| headers.get("x-api-key").and_then(|value| value.to_str().ok()))
        // Gemini SDKs send their key in this header.
        .or_else(|| headers.get("x-goog-api-key").and_then(|value| value.to_str().ok()))
}

/// The configured client whose key the request carries.
pub(crate) fn client_name(config: &crate::config::Config, headers: &HeaderMap) -> Option<String> {
    let provided: [u8; 32] = Sha256::digest(client_key(headers)?.as_bytes()).into();
    let mut client = None;
    for (name, key) in &config.keys {
        let expected: [u8; 32] = Sha256::digest(key.expose().as_bytes()).into();
        if constant_time_equal(&expected, &provided) {
            client = Some(name.clone());
        }
    }
    client
}

/// Whether a connection accepted earlier still has a configured key, as each WebSocket turn checks: a key removed
/// from the settings ends the access it gave. Reference: CLIProxyAPI b9bb031d.
pub(crate) fn still_authorized(config: &crate::config::Config, headers: &HeaderMap) -> bool {
    config.keys.is_empty() || client_name(config, headers).is_some()
}

/// The format a client of this path reads errors in.
fn source_format(path: &str) -> Format {
    if path.starts_with("/v1/messages") {
        Format::Claude
    } else if path.starts_with("/v1beta/") {
        Format::Gemini
    } else {
        Format::Responses
    }
}

async fn authenticate(State(gateway): State<Arc<Gateway>>, request: Request<Body>, next: Next) -> Response {
    let config = gateway.config();
    let client = client_name(&config, request.headers());
    if let Some(trace) = request.extensions().get::<Trace>() {
        trace.edit(|record| record.caller.client = client.clone().unwrap_or_else(|| "anonymous".into()));
    }
    // Without keys, only this machine is served, even if the last key was removed while listening on a network. A
    // trusted proxy on this machine connects over loopback, so the address it forwards decides.
    let remote = |ip: std::net::IpAddr| !ip.to_canonical().is_loopback();
    let remote = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .is_some_and(|info| remote(info.0.ip()))
        || request
            .extensions()
            .get::<Trace>()
            .map(|trace| trace.edit(|record| (record.caller.peer_ip, record.caller.client_ip)))
            // A trusted proxy whose forwarded address cannot be read has an unknown caller, who may be anyone.
            .is_some_and(|(peer, client)| peer.is_some() && client.is_none_or(remote));
    let refused = if client.is_some() {
        None
    } else if remote || !config.keys.is_empty() {
        Some("invalid or missing client API key")
    } else if from_browser(&request) {
        Some("requests from a web browser need a client API key")
    } else {
        None
    };
    if let Some(reason) = refused {
        return error_response(source_format(request.uri().path()), Error::Authentication(reason.into()));
    }
    next.run(request).await
}

/// Whether a request may come from a web page. Serving this machine without a key trusts its programs, not every site
/// open in its browser: a page can open a WebSocket or send a form-like POST to loopback without any CORS check, and
/// a page on a name rebound to 127.0.0.1 can even read the replies. Coding clients send none of these signs.
fn from_browser(request: &Request<Body>) -> bool {
    let headers = request.headers();
    if headers.contains_key("origin") || headers.keys().any(|name| name.as_str().starts_with("sec-fetch-")) {
        return true;
    }
    let host = headers.get("host").and_then(|value| value.to_str().ok()).or(request.uri().host());
    host.is_some_and(|host| !local_host(host))
}

/// Whether a `Host` names this machine without asking DNS: `localhost` or an IP address, with or without a port.
fn local_host(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(rest),
        None => host.rsplit_once(':').filter(|(_, port)| port.parse::<u16>().is_ok()).map_or(host, |(name, _)| name),
    };
    name.eq_ignore_ascii_case("localhost") || name.parse::<std::net::IpAddr>().is_ok()
}

async fn handle(
    gateway: Arc<Gateway>,
    format: Format,
    headers: HeaderMap,
    body: Bytes,
    operation: Operation,
    trace: Trace,
) -> Response {
    match object(&body) {
        Ok(body) => serve(gateway, format, headers, body, operation, trace).await,
        Err(error) => error_response(format, error),
    }
}

fn object(body: &Bytes) -> Result<Value, Error> {
    match serde_json::from_slice::<Value>(body) {
        Ok(body) if body.is_object() => Ok(body),
        _ => Err(Error::InvalidRequest("body must be a JSON object".into())),
    }
}

async fn serve(
    gateway: Arc<Gateway>,
    format: Format,
    headers: HeaderMap,
    body: Value,
    operation: Operation,
    trace: Trace,
) -> Response {
    let compact_trigger =
        format == Format::Responses && operation == Operation::Generate && crate::compaction::triggered(&body);
    let recorded = if compact_trigger { Operation::Compact } else { operation };
    let session = session_identity(&headers, &body);
    trace.request(&body, recorded, session.clone());
    // The code that writes into these fields replaces a value of another type, so a malformed one would be dropped
    // or overwritten silently, or only fail at the upstream after it was rewritten. Every route refuses it alike.
    for field in ["reasoning", "output_config", "metadata"] {
        if body.get(field).is_some_and(|value| !value.is_null() && !value.is_object()) {
            return error_response(format, Error::InvalidRequest(format!("{field} must be an object")));
        }
    }
    for field in ["messages", "contents", "system", "tools"] {
        if body[field].as_array().is_some_and(|entries| !entries.iter().all(Value::is_object)) {
            return error_response(format, Error::InvalidRequest(format!("each {field} entry must be an object")));
        }
    }
    if body.get("stream").is_some_and(|value| !value.is_boolean()) {
        return error_response(format, Error::InvalidRequest("stream must be a boolean".into()));
    }
    match gateway.execute(format, headers, body, operation, session, &trace).await {
        Ok(response) => response,
        Err(error) => error_response(format, error),
    }
}

async fn chat(
    State(gateway): State<Arc<Gateway>>,
    Extension(trace): Extension<Trace>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(gateway, Format::Chat, headers, body, Operation::Generate, trace).await
}
async fn responses(
    State(gateway): State<Arc<Gateway>>,
    Extension(trace): Extension<Trace>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(gateway, Format::Responses, headers, body, Operation::Generate, trace).await
}
async fn messages(
    State(gateway): State<Arc<Gateway>>,
    Extension(trace): Extension<Trace>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(gateway, Format::Claude, headers, body, Operation::Generate, trace).await
}
async fn response_tokens(
    State(gateway): State<Arc<Gateway>>,
    Extension(trace): Extension<Trace>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(gateway, Format::Responses, headers, body, Operation::CountTokens, trace).await
}
async fn count_tokens(
    State(gateway): State<Arc<Gateway>>,
    Extension(trace): Extension<Trace>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(gateway, Format::Claude, headers, body, Operation::CountTokens, trace).await
}
async fn search(
    State(gateway): State<Arc<Gateway>>,
    Extension(trace): Extension<Trace>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(gateway, Format::Responses, headers, body, Operation::Search, trace).await
}
async fn compact(
    State(gateway): State<Arc<Gateway>>,
    Extension(trace): Extension<Trace>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(gateway, Format::Responses, headers, body, Operation::Compact, trace).await
}

/// The Gemini API names the model and what to do with it in the path, as in `gemini-4-neon:streamGenerateContent`.
/// The body carries them on to the gateway like the other routes' bodies do.
async fn gemini(
    State(gateway): State<Arc<Gateway>>,
    Extension(trace): Extension<Trace>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (model, stream) = match name.rsplit_once(':') {
        Some((model, "generateContent")) => (model, false),
        Some((model, "streamGenerateContent")) => (model, true),
        _ => return error_response(Format::Gemini, not_found(&format!("{name} is not a Gemini action proxi serves"))),
    };
    let mut body = match object(&body) {
        Ok(body) => body,
        Err(error) => return error_response(Format::Gemini, error),
    };
    body["model"] = model.into();
    body["stream"] = stream.into();
    serve(gateway, Format::Gemini, headers, body, Operation::Generate, trace).await
}

async fn gemini_models(State(gateway): State<Arc<Gateway>>) -> Json<Value> {
    Json(crate::models::client::gemini_list(gateway.available_models()))
}

async fn gemini_model(State(gateway): State<Arc<Gateway>>, Path(id): Path<String>) -> Response {
    match crate::models::client::gemini_detail(gateway.available_models(), &id) {
        Some(model) => Json(model).into_response(),
        None => error_response(Format::Gemini, not_found("model not found")),
    }
}

fn not_found(message: &str) -> Error {
    Error::Upstream { status: 404, message: message.into(), retry_after: None }
}

async fn models(
    State(gateway): State<Arc<Gateway>>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
    Json(crate::models::client::list(gateway.available_models(), &headers, &query))
}

async fn model_detail(State(gateway): State<Arc<Gateway>>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    match crate::models::client::detail(gateway.available_models(), &id, &headers) {
        Some(model) => Json(model).into_response(),
        None => error_response(Format::Responses, not_found("model not found")),
    }
}

/// The error body a client of `format` reads. Internal failures keep their detail out of it.
pub(super) fn error_json(format: Format, error: Error) -> Value {
    let status = error.status();
    match error {
        Error::Relayed { body, .. } => *body,
        Error::Storage(_) | Error::Json(_) | Error::Configuration(_) => {
            formats::error_body(format, status, "proxy could not process this request")
        }
        error => formats::error_body(format, status, &error.to_string()),
    }
}

fn error_response(format: Format, error: Error) -> Response {
    let retry_after = error.retry_after();
    let plan_limit = error.plan_limit().to_vec();
    let code = StatusCode::from_u16(error.status()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut response = (code, Json(error_json(format, error))).into_response();
    for (name, value) in plan_limit {
        if let (Ok(name), Ok(value)) = (HeaderName::try_from(name), HeaderValue::from_str(&value)) {
            response.headers_mut().insert(name, value);
        }
    }
    if let Some(delay) = retry_after
        && let Ok(value) = HeaderValue::from_str(&delay.as_secs().max(1).to_string())
    {
        response.headers_mut().insert("retry-after", value);
        // The OpenAI and Anthropic SDKs would otherwise retry a wait of hours or days.
        if delay > Duration::from_secs(300) {
            response.headers_mut().insert("x-should-retry", HeaderValue::from_static("false"));
        }
    }
    response
}
