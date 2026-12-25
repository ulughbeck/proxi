//! What the integration tests share: a scripted upstream, gateways pointed at it, and requests to them.
//!
//! The scripted upstream serves the Responses and Messages endpoints. Each account token has its own handler, which
//! sees how many requests that token sent before. Tests add whatever else their upstream must serve, such as model
//! lists or a WebSocket endpoint, as extra routes.

#![allow(dead_code)]

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use chrono::Utc;
use futures_util::future::BoxFuture;
use http_body_util::BodyExt;
use proxi::auth::{Credentials, Secret, Store};
use proxi::providers::{AnthropicApi, AnthropicOAuth, OpenAiApi, OpenAiOAuth, OpenAiSiwc, Registry};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};
use tower::ServiceExt;

pub type Handler = Arc<dyn Fn(usize, Value) -> BoxFuture<'static, Response> + Send + Sync>;

/// Answers with the future the handler returns. The handler gets the number of earlier requests with the same token,
/// and the request body.
pub fn handle<F, R>(handler: F) -> Handler
where
    F: Fn(usize, Value) -> R + Send + Sync + 'static,
    R: Future<Output = Response> + Send + 'static,
{
    Arc::new(move |count, body| Box::pin(handler(count, body)))
}

/// Answers at once.
pub fn reply(handler: impl Fn(usize, Value) -> Response + Send + Sync + 'static) -> Handler {
    handle(move |count, body| std::future::ready(handler(count, body)))
}

/// Answers after a delay.
pub fn after(delay: Duration, handler: impl Fn(usize, Value) -> Response + Send + Sync + 'static) -> Handler {
    let handler = Arc::new(handler);
    handle(move |count, body| {
        let handler = handler.clone();
        async move {
            tokio::time::sleep(delay).await;
            handler(count, body)
        }
    })
}

/// Answers as ChatGPT does, with `responses_hello`.
pub fn chatgpt() -> Handler {
    reply(|_, body| responses_hello(&body))
}

/// Answers as Claude does, with `claude_hello`.
pub fn claude() -> Handler {
    reply(|_, body| claude_hello(&body))
}

/// A request the scripted upstream received.
#[derive(Clone, Debug)]
pub struct Received {
    pub token: String,
    pub path: String,
    pub headers: HeaderMap,
    pub body: Value,
}

#[derive(Clone, Default)]
struct Scripts {
    handlers: Arc<std::collections::HashMap<String, Handler>>,
    received: Arc<Mutex<Vec<Received>>>,
}

pub struct Server {
    pub url: String,
    received: Arc<Mutex<Vec<Received>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    /// The tokens of the scripted requests received so far, in order.
    pub fn calls(&self) -> Vec<String> {
        self.received().into_iter().map(|received| received.token).collect()
    }

    /// The scripted requests received so far, in order.
    pub fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }
}

async fn dispatch(State(scripts): State<Scripts>, uri: Uri, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let token = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .or_else(|| headers.get("x-api-key").and_then(|value| value.to_str().ok()))
        .unwrap_or_default()
        .to_string();
    let count = {
        let mut received = scripts.received.lock().unwrap();
        let count = received.iter().filter(|received| received.token == token).count();
        received.push(Received { token: token.clone(), path: uri.path().into(), headers, body: body.clone() });
        count
    };
    match scripts.handlers.get(&token) {
        Some(handler) => handler(count, body).await,
        None => (StatusCode::UNAUTHORIZED, Json(json!({"error":{"message":"unknown token"}}))).into_response(),
    }
}

pub async fn start(handlers: Vec<(&str, Handler)>) -> Server {
    start_with(handlers, Router::new()).await
}

/// A scripted upstream that also serves `routes`. Requests to them are not recorded.
pub async fn start_with(handlers: Vec<(&str, Handler)>, routes: Router) -> Server {
    let scripts = Scripts {
        handlers: Arc::new(handlers.into_iter().map(|(token, handler)| (token.to_string(), handler)).collect()),
        received: Default::default(),
    };
    let received = scripts.received.clone();
    let router = Router::new()
        .route("/responses", post(dispatch))
        .route("/alpha/search", post(dispatch))
        .route("/v1/messages", post(dispatch))
        .with_state(scripts)
        .merge(routes);
    listen(router, received).await
}

/// Serves any router, such as a proxy's or a token endpoint. It records nothing.
pub async fn serve(router: Router) -> Server {
    listen(router, Default::default()).await
}

async fn listen(router: Router, received: Arc<Mutex<Vec<Received>>>) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    Server { url, received, task }
}

/// Claude's profile endpoint, which names the account and its organization.
pub fn claude_profile() -> Router {
    Router::new().route(
        "/api/oauth/profile",
        get(|| async {
            Json(json!({
                "account":{"uuid":"resolved-account","email":"test@example.invalid"},
                "organization":{"uuid":"11111111-2222-3333-4444-555555555555"}
            }))
        }),
    )
}

pub fn sse_body(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap_or("message")))
        .collect()
}

/// A stream of events, each named after its `type`, sent in one piece.
pub fn sse(events: &[Value]) -> Response {
    ([("content-type", "text/event-stream")], sse_body(events)).into_response()
}

/// A stream sent in seven-byte pieces, so events and lines cross chunk boundaries.
pub fn split(body: String) -> Response {
    let chunks = body
        .as_bytes()
        .chunks(7)
        .map(|chunk| Ok::<_, std::convert::Infallible>(Bytes::copy_from_slice(chunk)))
        .collect::<Vec<_>>();
    ([("content-type", "text/event-stream")], Body::from_stream(futures_util::stream::iter(chunks))).into_response()
}

/// A successful Responses stream that says `text`, with the output only in its items.
pub fn responses_text(text: &str) -> Response {
    sse(&[
        json!({"type":"response.created","response":{"id":"resp-1"}}),
        json!({"type":"response.output_text.delta","output_index":0,"delta":text}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}}),
        json!({"type":"response.completed","response":{"id":"resp-1","object":"response","status":"completed","output":[],"usage":{"input_tokens":1,"output_tokens":1}}}),
    ])
}

/// The Responses stream ChatGPT sends for `body`: it says hello and completes with that output, the request's model,
/// usage, and a field proxi does not know.
pub fn responses_hello_events(body: &Value) -> Vec<Value> {
    vec![
        json!({"type":"response.created","response":{"id":"resp-1","model":body["model"]}}),
        json!({"type":"response.output_text.delta","output_index":0,"delta":"hello"}),
        json!({"type":"response.completed","response":{"id":"resp-1","object":"response","status":"completed",
            "model":body["model"],
            "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}],
            "usage":{"input_tokens":10,"output_tokens":1},"native_extension":{"retained":true}}}),
    ]
}

/// `responses_hello_events`, sent in small pieces.
pub fn responses_hello(body: &Value) -> Response {
    split(sse_body(&responses_hello_events(body)))
}

/// A Claude message saying hello, streamed in small pieces when the request streams.
pub fn claude_hello(body: &Value) -> Response {
    claude_block(body, json!({"type":"text","text":"hello"}))
}

/// A Claude message with one text or tool-use block, streamed in small pieces when the request streams. The full
/// message carries a field proxi does not know.
pub fn claude_block(body: &Value, block: Value) -> Response {
    let tool = block["type"] == "tool_use";
    let stop = if tool { "tool_use" } else { "end_turn" };
    if body["stream"] != true {
        return Json(json!({"id":"msg-1","type":"message","role":"assistant","model":body["model"],"content":[block],
            "stop_reason":stop,"usage":{"input_tokens":5,"output_tokens":1},"native_extension":true}))
        .into_response();
    }
    let (start, delta) = if tool {
        (
            json!({"type":"tool_use","id":block["id"],"name":block["name"],"input":{}}),
            json!({"type":"input_json_delta","partial_json":block["input"].to_string()}),
        )
    } else {
        (json!({"type":"text","text":""}), json!({"type":"text_delta","text":block["text"]}))
    };
    split(sse_body(&[
        json!({"type":"message_start","message":{"id":"msg-1","model":body["model"],"usage":{"input_tokens":5,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":start}),
        json!({"type":"content_block_delta","index":0,"delta":delta}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":1}}),
        json!({"type":"message_stop"}),
    ]))
}

/// A successful Messages stream that says `text`, sent in one piece.
pub fn claude_text(text: &str) -> Response {
    sse(&[
        json!({"type":"message_start","message":{"id":"msg-1","type":"message","role":"assistant","content":[],"usage":{"input_tokens":1,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
        json!({"type":"message_stop"}),
    ])
}

pub fn status(code: u16, body: Value) -> Response {
    (StatusCode::from_u16(code).unwrap(), Json(body)).into_response()
}

/// A rate limit that asks for a minute's wait.
pub fn limited() -> Response {
    let mut response = status(429, json!({"error":{"message":"limited"}}));
    response.headers_mut().insert("retry-after", "60".parse().unwrap());
    response
}

/// ChatGPT's spent usage limit, which resets in two hours when `resets` is set.
pub fn usage_limit(resets: bool) -> Value {
    let mut error = json!({"type":"usage_limit_reached","message":"The usage limit has been reached"});
    if resets {
        error["resets_in_seconds"] = 7200.into();
    }
    json!({"error":error})
}

/// A subscription login valid for another hour.
pub fn credentials(token: &str) -> Credentials {
    Credentials {
        access_token: Secret::new(token),
        refresh_token: Some(Secret::new("refresh")),
        expires_at: Some(Utc::now() + chrono::Duration::hours(1)),
        account_id: Some("account".into()),
        email: Some("test@example.invalid".into()),
        device_id: Some("a".repeat(64)),
        ..Credentials::default()
    }
}

/// An unsigned JWT with this payload.
pub fn jwt(payload: Value) -> String {
    format!("header.{}.signature", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string()))
}

/// Every built-in provider, pointed at `url`, with its token endpoint at `/token`.
pub fn registry(url: &str) -> Registry {
    let token_url = format!("{url}/token");
    let mut registry = Registry::default();
    registry.register(Arc::new(OpenAiOAuth::with_endpoints(url, &token_url))).unwrap();
    registry.register(Arc::new(OpenAiSiwc::with_endpoints(url, &token_url))).unwrap();
    registry.register(Arc::new(OpenAiApi::with_endpoint(url))).unwrap();
    registry.register(Arc::new(AnthropicOAuth::with_endpoints(url, &token_url))).unwrap();
    registry.register(Arc::new(AnthropicApi::with_endpoint(url))).unwrap();
    registry
}

/// The store `gateway` saved its accounts in.
pub fn store(dir: &tempfile::TempDir) -> Store {
    Store::new(dir.path().join("auth"))
}

/// A gateway whose accounts, given as provider and token, are all served by `upstream`. Each account is named after
/// its token. `config` is the text of `config.toml`.
pub fn gateway(upstream: &Server, accounts: &[(&str, &str)], config: &str) -> (Arc<Gateway>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    for (provider, token) in accounts {
        let credentials =
            if provider.ends_with("-api") { Credentials::api_key(token).unwrap() } else { credentials(token) };
        store.insert(provider, credentials, Some(token)).unwrap();
    }
    let path = dir.path().join("config.toml");
    std::fs::write(&path, config).unwrap();
    let config = proxi::config::Config::load(&path).unwrap();
    (Gateway::load(registry(&upstream.url), store, Settings { config, ..Settings::default() }).unwrap(), dir)
}

/// A JSON request to the gateway, ready for more headers.
pub fn request(path: &str) -> axum::http::request::Builder {
    Request::post(path).header("content-type", "application/json")
}

pub async fn send(gateway: &Arc<Gateway>, request: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let response = gateway.router().oneshot(request).await.unwrap();
    let (status, headers) = (response.status(), response.headers().clone());
    let body: Bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8_lossy(&body).into_owned())
}

pub async fn call(gateway: &Arc<Gateway>, path: &str, body: Value) -> (StatusCode, HeaderMap, String) {
    send(gateway, request(path).body(Body::from(body.to_string())).unwrap()).await
}

pub async fn get_json(gateway: &Arc<Gateway>, path: &str) -> Value {
    let (status, _, text) = send(gateway, Request::get(path).body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    serde_json::from_str(&text).unwrap()
}

/// The data of each event in a stream, decoded as JSON. `[DONE]` and other non-JSON data are left out.
pub fn events(text: &str) -> Vec<Value> {
    let mut decoder = proxi::sse::SseDecoder::default();
    let mut events = decoder.push(text.as_bytes());
    events.extend(decoder.finish());
    events.iter().filter_map(|event| serde_json::from_str(&event.data).ok()).collect()
}

/// A WebSocket to a gateway's Responses endpoint.
pub async fn connect(proxy: &Server) -> wreq::ws::WebSocket {
    connect_with(proxy, None).await
}

pub async fn connect_with(proxy: &Server, key: Option<&str>) -> wreq::ws::WebSocket {
    let mut request = proxi::gateway::http_client()
        .unwrap()
        .websocket(format!("{}/v1/responses", proxy.url.replace("http://", "ws://")));
    if let Some(key) = key {
        request = request.header("authorization", format!("Bearer {key}"));
    }
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    response.into_websocket().await.unwrap()
}

pub async fn send_event(ws: &mut wreq::ws::WebSocket, event: Value) {
    ws.send(wreq::ws::message::Message::text(event.to_string())).await.unwrap();
}

/// The next event on a WebSocket, waiting up to five seconds.
pub async fn next_event(ws: &mut wreq::ws::WebSocket) -> Value {
    let message = tokio::time::timeout(Duration::from_secs(5), ws.recv()).await.unwrap().unwrap().unwrap();
    serde_json::from_str(message.to_text().unwrap()).unwrap()
}

/// The events up to the end of a turn: its completion or an error.
pub async fn until_done(ws: &mut wreq::ws::WebSocket) -> Vec<Value> {
    let mut events = Vec::new();
    loop {
        let event = next_event(ws).await;
        let end = matches!(event["type"].as_str(), Some("response.completed" | "error"));
        events.push(event);
        if end {
            return events;
        }
    }
}
