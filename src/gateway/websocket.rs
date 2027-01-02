//! Responses WebSocket bridge. An accepted upstream turn is never replayed.

use crate::auth::{Account, Credentials};
use crate::formats::End;
use crate::formats::responses::{Sequence, private_event};
use crate::gateway::routing::PoolState;
use crate::gateway::stream::{BOOTSTRAP_BYTES, BOOTSTRAP_EVENTS, BOOTSTRAP_WAIT, Refusal, STALL_WAIT};
use crate::gateway::{Attempt, Tries};
use crate::ir::{Format, Upstream};
use crate::observability::{AttemptTrace, Outcome, Trace};
use crate::providers::{Operation, PreparedRequest, Request};
use crate::{Error, Gateway, Result};
use axum::Extension;
use axum::extract::{
    State, WebSocketUpgrade,
    ws::{Message, WebSocket},
};
use axum::http::HeaderMap;
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use tracing::Instrument;
use wreq::ws::message::Message as UpstreamMessage;

pub(crate) async fn upgrade(
    State(gateway): State<Arc<Gateway>>,
    Extension(connection): Extension<Trace>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let (limit, span) = (crate::gateway::MAX_BODY, tracing::Span::current());
    ws.max_message_size(limit).max_frame_size(limit).on_upgrade(move |mut socket| {
        let relay = async move {
            if let Err(error) = serve(&gateway, &headers, &mut socket, &connection).await {
                let _ = socket.send(Message::Text(error_frame(error).to_string().into())).await;
            }
            let _ = socket.close().await;
        };
        // The connection outlives its upgrade request, whose ID its log lines keep.
        relay.instrument(span)
    })
}

/// An error as the frame the upstream sends for a failed request: the HTTP error body with its status and headers,
/// so the client learns the kind of error and how long to wait. Reference: CLIProxyAPI
/// buildResponsesWebsocketErrorPayload.
fn error_frame(error: Error) -> Value {
    let status = error.status();
    let retry_after = error.retry_after();
    let plan_limit = error.plan_limit().to_vec();
    let mut frame = crate::gateway::http::error_json(Format::Responses, error);
    frame["type"] = "error".into();
    frame["status"] = status.into();
    if let Some(delay) = retry_after {
        frame["headers"] = json!({ "retry-after": delay.as_secs().max(1).to_string() });
    }
    for (name, value) in plan_limit {
        frame["headers"][name] = value.into();
    }
    frame
}

async fn serve(gateway: &Arc<Gateway>, headers: &HeaderMap, socket: &mut WebSocket, connection: &Trace) -> Result<()> {
    let first = tokio::time::timeout(Duration::from_secs(60), read(socket))
        .await
        .map_err(|_| Error::InvalidRequest("WebSocket initial request timed out".into()))??;
    let Some(mut body) = first else { return Ok(()) };
    let trace = connection.child();
    let _guard = crate::observability::RequestGuard(Some(trace.clone()));
    let session_key = crate::gateway::session_identity(headers, &body);
    trace.request(&body, Operation::WebSocket, session_key.clone());
    trace.edit(|record| record.stream = true);
    let fail = |error: Error| {
        trace.edit(|record| record.status = Some(error.status()));
        trace.finish(Outcome::Error);
        error
    };
    if body["type"] != "response.create" {
        return Err(fail(Error::InvalidRequest("first event must be response.create".into())));
    }
    let routed = body["model"]
        .as_str()
        .filter(|model| !model.is_empty() && model.len() <= 256)
        .ok_or_else(|| fail(Error::InvalidRequest("response.create requires a model".into())))?
        .to_owned();
    let (routed, thinking) = crate::gateway::routed(&routed);
    let model = gateway.route_model(&routed).map_err(fail)?.1;
    if let Some(thinking) = thinking {
        crate::thinking::apply(Upstream::Responses, &mut body, thinking, model);
    }
    let binding = session_key.as_ref().map(|session| format!("{routed}:{session}"));
    let session = session_key.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if let (Some(binding), Some(parent)) = (&binding, crate::gateway::review_parent(headers)) {
        gateway.inherit(binding, &parent);
    }
    let writer = gateway.compacted_on(binding.as_deref(), &body).await;
    let candidates = gateway
        .select(&routed, binding.as_deref(), writer.as_deref(), Operation::WebSocket, &trace)
        .await
        .map_err(fail)?;
    let candidates = gateway.for_images(candidates, crate::formats::responses::requests_images(&body));
    let link = Link { gateway, headers, session: &session, session_key: session_key.as_deref(), connection };
    let open = TurnOpen { body: &body, model, binding: binding.as_deref(), midstream: false };
    match link.open(candidates, &mut Tries::default(), open, &trace).await {
        Opened::Ready(started) => {
            let Started { relay, connected, backlog } = *started;
            relay.run(socket, connected, backlog, &routed, model, trace).await
        }
        Opened::Fallback => fallback(gateway, headers, socket, body, session_key, connection, trace).await,
        Opened::Stopped(error) => Err(fail(error)),
        Opened::Refused { error, frames, tried } => {
            // The client has seen nothing of the turn, so it gets the upstream's own error rather than a summary of it.
            let Some(mut frames) = frames else {
                let error =
                    gateway.pool_cooldown_error(error, &routed, writer.as_deref(), Operation::WebSocket, &tried);
                return Err(fail(error));
            };
            let mut overload = None;
            if let Some(last) = frames.last_mut()
                && let Ok(mut value) = serde_json::from_str::<Value>(last)
            {
                if error.status() == 429
                    && let Some((wait, plan_headers)) =
                        gateway.pool_recovery(&routed, writer.as_deref(), Operation::WebSocket)
                {
                    crate::gateway::stream::fit_waits(&mut value, Some(wait));
                    crate::gateway::stream::fit_resets(&mut value, wait);
                    if !value["headers"].is_object() {
                        value["headers"] = json!({});
                    }
                    value["headers"]["retry-after"] = (wait.as_secs() + 1).to_string().into();
                    for (name, val) in plan_headers {
                        value["headers"][name] = val.into();
                    }
                } else if matches!(error.status(), 502 | 503) && overloaded(&value) {
                    fit_pool_wait(
                        gateway.pool_state(&routed, writer.as_deref(), Operation::WebSocket, &tried),
                        &mut value,
                    );
                    overload = Some(error.to_string());
                }
                *last = value.to_string();
            }
            trace.edit(|record| record.status = Some(error.status()));
            trace.finish(Outcome::Error);
            let codex_client = crate::gateway::codex_client(headers);
            let mut sequence = Sequence::default();
            for mut frame in frames {
                let mut value: Value = serde_json::from_str(&frame).unwrap_or_default();
                if value["type"].as_str().is_some_and(|kind| private_event(kind, codex_client)) {
                    sequence.withhold(&value);
                    continue;
                }
                if sequence.renumber(&mut value) {
                    frame = value.to_string();
                }
                if socket.send(Message::Text(frame.into())).await.is_err() {
                    return Ok(());
                }
            }
            if let Some(reason) = overload {
                close(socket, BACKOFF, &reason).await;
            }
            Ok(())
        }
    }
}

/// What every account of a client connection shares.
#[derive(Clone, Copy)]
struct Link<'a> {
    gateway: &'a Gateway,
    headers: &'a HeaderMap,
    session: &'a str,
    /// The client's explicit session ID, when it named one.
    session_key: Option<&'a str>,
    connection: &'a Trace,
}

/// An account that took a turn, with the upstream socket and the frames it has sent so far.
struct Started<'a> {
    relay: Relay<'a>,
    connected: Connected,
    backlog: Backlog,
}

/// How an event found an account to start on.
enum Opened<'a> {
    /// The account took the turn.
    Ready(Box<Started<'a>>),
    /// The account has no WebSocket endpoint, so the HTTP fallback applies.
    Fallback,
    /// An error no other account would answer differently.
    Stopped(Error),
    /// Every account refused the turn before any output. `frames` are what the last one sent, if it sent any.
    /// `tried` are the accounts the event went to.
    Refused { error: Error, frames: Option<Vec<String>>, tried: Vec<String> },
}

/// Parameters for opening a turn on a candidate account.
#[derive(Clone, Copy)]
struct TurnOpen<'a> {
    body: &'a Value,
    model: &'a str,
    binding: Option<&'a str>,
    midstream: bool,
}

impl<'a> Link<'a> {
    fn relay(self, account: Arc<Account>, binding: Option<&str>, alone: bool) -> Relay<'a> {
        Relay {
            gateway: self.gateway,
            login: account.login(),
            account,
            headers: self.headers,
            session: self.session,
            session_key: self.session_key,
            binding: binding.map(str::to_owned),
            connection: self.connection,
            alone,
        }
    }

    /// Offers the event to each account in turn until one takes it, within the attempts `tries` has left. A turn
    /// already running on the client's socket cannot use the HTTP fallback, so `midstream` skips an account without a
    /// WebSocket endpoint.
    async fn open(
        self,
        candidates: Vec<Arc<Account>>,
        tries: &mut Tries,
        open: TurnOpen<'_>,
        trace: &Trace,
    ) -> Opened<'a> {
        let TurnOpen { body, model, binding, midstream } = open;
        let alone = candidates.len() == 1;
        let mut last_error = Error::Upstream {
            status: 503,
            message: "no account accepted the WebSocket connection".into(),
            retry_after: None,
        };
        // The frames of the last account that refused the turn before any output, for the client if no other
        // account takes it.
        let mut refused: Option<Vec<String>> = None;
        let mut tried = Vec::new();
        for (index, account) in candidates.into_iter().enumerate() {
            if !self.gateway.admits(tries, &account, model, trace) {
                continue;
            }
            if !account.provider.supports_websocket() {
                if midstream {
                    continue;
                }
                return Opened::Fallback;
            }
            if index > 0 || midstream {
                self.gateway.reserve(binding, &account, trace);
            }
            tried.push(account.id.clone());
            let relay = self.relay(account, binding, alone);
            let mut connected = match relay.connect(body, model, trace).await {
                Ok(Some(connected)) => connected,
                Ok(None) if midstream => continue,
                Ok(None) => return Opened::Fallback,
                Err(Attempt::Next(error)) => {
                    trace.event("failover", json!({"account":relay.account.id,"status":error.status()}));
                    last_error = error;
                    refused = None;
                    continue;
                }
                Err(Attempt::Stop(error)) => return Opened::Stopped(error),
            };
            match relay.bootstrap(&mut connected, model).await {
                Bootstrap::Committed(backlog) => {
                    return Opened::Ready(Box::new(Started { relay, connected, backlog }));
                }
                Bootstrap::Refused { error, frames } => {
                    trace.event("failover", json!({"account":relay.account.id,"status":error.status()}));
                    last_error = error;
                    refused = (!frames.is_empty()).then_some(frames);
                }
            }
        }
        Opened::Refused { error: last_error, frames: refused, tried }
    }
}

/// One client connection relayed to one account's upstream WebSocket.
struct Relay<'a> {
    gateway: &'a Gateway,
    account: Arc<Account>,
    /// The account's login when the connection opened, which a suspension is recorded against.
    login: u64,
    headers: &'a HeaderMap,
    session: &'a str,
    /// The client's explicit session ID, when it named one.
    session_key: Option<&'a str>,
    /// The client session's key in the routing table, when the client named a session.
    binding: Option<String>,
    connection: &'a Trace,
    /// No other account can take the connection.
    alone: bool,
}

impl<'a> Relay<'a> {
    fn link(&self) -> Link<'a> {
        Link {
            gateway: self.gateway,
            headers: self.headers,
            session: self.session,
            session_key: self.session_key,
            connection: self.connection,
        }
    }

    fn prepare(&self, body: Value, model: &str, credentials: &Credentials) -> Result<PreparedRequest> {
        let listed = self.gateway.listed_variants(&self.account, model);
        let images = self.gateway.config().account(&self.account.id).image_generation;
        let sent = (images != crate::config::ImageGeneration::Auto).then(|| body.clone());
        let mut prepared = self.account.provider.prepare(
            Request {
                model,
                headers: self.headers,
                body,
                stream: true,
                operation: Operation::WebSocket,
                session_id: self.session,
                client_session: self.binding.is_some(),
                native: true,
                listed: &listed,
            },
            credentials,
        )?;
        if let Some(sent) = &sent {
            self.account.provider.fit_images(&mut prepared.body, sent, images);
        }
        Ok(prepared)
    }

    /// Opens the upstream socket and returns it with the prepared first event. `None` means the upstream has no
    /// WebSocket endpoint, so the HTTP fallback applies.
    async fn connect(
        &self,
        body: &Value,
        model: &str,
        trace: &Trace,
    ) -> std::result::Result<Option<Connected>, Attempt> {
        let client = self.gateway.clients.get(self.account.provider.http_profile());
        let limit = crate::gateway::MAX_BODY;
        let mut credentials = self.gateway.credentials(&self.account, client, None).await?;
        let mut refreshed = false;
        loop {
            let prepared = self
                .prepare(body.clone(), model, &credentials)
                .map_err(|error| self.gateway.unprepared(&self.account, error))?;
            let attempt = trace.attempt(&self.account, model, &prepared.body);
            let request = client
                .websocket(crate::transport::websocket_url(&prepared.url)?)
                .headers(prepared.headers)
                .max_message_size(limit)
                .max_frame_size(limit);
            let dispatch = self.gateway.dispatch(self.login);
            let mut response = match request.send().await {
                Ok(response) => response,
                Err(error) if error.is_connect() => {
                    attempt.error(&error);
                    attempt.finish(Outcome::ConnectError);
                    return Err(Attempt::Next(Error::Transport(error)));
                }
                Err(error) => {
                    attempt.error(&error);
                    attempt.finish(Outcome::TransportError);
                    return Err(Attempt::Stop(Error::Transport(error)));
                }
            };
            self.gateway.observe(&self.account, self.account.provider.usage_from_headers(response.headers()));
            let status = response.status().as_u16();
            attempt.headers(status, response.headers());
            match status {
                101 => {
                    let upstream = response.into_websocket().await.map_err(Error::Transport)?;
                    return Ok(Some(Connected {
                        upstream,
                        first: prepared.body,
                        credentials,
                        dispatch,
                        attempt,
                        restore: prepared.restore,
                    }));
                }
                401 if !refreshed && credentials.refresh_token.is_some() => {
                    attempt.error("upstream rejected the access token (401); refreshing it");
                    attempt.finish(Outcome::TokenRefresh);
                    refreshed = true;
                    let rejected = credentials.access_token.expose().to_string();
                    credentials = self.gateway.credentials(&self.account, client, Some(&rejected)).await?;
                }
                404 | 405 | 426 | 501 => {
                    attempt.finish(Outcome::HttpFallback);
                    return Ok(None);
                }
                _ => {
                    // The body says why, such as a usage limit and when it resets.
                    let headers = response.headers().clone();
                    let mut body = Vec::new();
                    while body.len() < 64 * 1024
                        && let Some(Ok(frame)) = response.frame().await
                        && let Ok(chunk) = frame.into_data()
                    {
                        body.extend_from_slice(&chunk);
                    }
                    if crate::providers::signature_block(status, &body) {
                        attempt.error("error code: 1010");
                        attempt.finish(Outcome::Rejected);
                        return Err(Attempt::Stop(Error::Upstream {
                            status,
                            message: "error code: 1010".into(),
                            retry_after: None,
                        }));
                    }
                    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    attempt.value(Upstream::Responses, &body);
                    let message = crate::gateway::upstream_message(&body)
                        .unwrap_or_else(|| format!("WebSocket upgrade returned HTTP {status}"));
                    attempt.error(&message);
                    attempt.finish(Outcome::Rejected);
                    let failure = self.account.provider.classify(status, &headers, &body);
                    let error = Error::Upstream { status: failure.status, message, retry_after: failure.retry_after };
                    return Err(self.gateway.failed(&self.account, dispatch, model, &failure, error, self.alone));
                }
            }
        }
    }

    /// Relays events both ways until either side closes. A turn in progress when the upstream closes is an error.
    async fn run(
        mut self,
        socket: &mut WebSocket,
        connected: Connected,
        mut backlog: Backlog,
        route: &str,
        model: &str,
        trace: Trace,
    ) -> Result<()> {
        let Connected { mut upstream, mut credentials, attempt, dispatch, restore, .. } = connected;
        let turn = Turn { trace, attempt, dispatch, restore, _busy: self.gateway.busy(&self.account) };
        let mut turn = Some(turn);
        let codex_client = crate::gateway::codex_client(self.headers);
        let mut route = route.to_string();
        let mut model = model.to_string();
        let mut active = true;
        let mut parser = crate::formats::parser(Upstream::Responses);
        let mut sequence = Sequence::default();
        // The running turn's request, while a new connection could still take it. The first turn never needs one.
        let mut resend: Option<Value> = None;
        // The running turn's request, and whether it continues an earlier response on this connection.
        let mut request: Option<Value> = None;
        let mut continues = false;
        // The accounts that refused the running turn before any output.
        let mut refused: Vec<String> = Vec::new();
        // The accounts the running turn has tried, so `routing.max-attempts` bounds the turn, not each move.
        let mut tries = Tries::default();
        // The running turn's first frames, held until it has output or ends as the first turn's are, so that a refusal
        // that follows `response.created` can still move the turn. The client has seen none of them.
        let mut held: Vec<String> = Vec::new();
        let mut held_bytes = 0;
        let mut hold_until: Option<tokio::time::Instant> = None;
        let mut reconnected = false;
        // Only a running turn can stall. The deadline restarts with each turn and each upstream event.
        let idle = tokio::time::sleep(IDLE_LIMIT);
        tokio::pin!(idle);
        loop {
            tokio::select! {
                () = &mut idle, if active => {
                    if let Some(turn) = &turn { turn.fail("upstream WebSocket stopped sending"); }
                    let _ = release(socket, &mut held).await;
                    return Err(upstream_error("upstream WebSocket stopped sending"));
                },
                // A turn that has held frames this long without output is committed, as the first turn is.
                () = async move {
                    match hold_until {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {
                    resend = None;
                    hold_until = None;
                    if !release(socket, &mut held).await { return Ok(()); }
                },
                incoming = socket.recv() => {
                    let text = match incoming {
                        Some(Ok(Message::Text(text))) => text,
                        Some(Ok(Message::Ping(bytes))) => {
                            let _ = socket.send(Message::Pong(bytes)).await;
                            continue;
                        }
                        Some(Ok(Message::Pong(_))) => continue,
                        Some(Ok(Message::Close(_)) | Err(_)) | None => return Ok(()),
                        Some(Ok(Message::Binary(_))) => {
                            return Err(Error::InvalidRequest("Responses accepts text events".into()));
                        }
                    };
                    let mut event = self.client_event(&text, &mut model, &credentials)?;
                    if event.is_some() {
                        // The client moves on, so the frames it is owed come first.
                        hold_until = None;
                        if !release(socket, &mut held).await { return Ok(()); }
                    }
                    if let Some(event) = &mut event {
                        let body = &mut event.body;
                        if body["type"] == "response.create" || !active {
                            if let Some(previous) = turn.take() { previous.finish(Outcome::Superseded); }
                            let trace = self.connection.child();
                            // Keep the client's requested model in the trace, and the prepared payload on the attempt.
                            let mut input: Value = serde_json::from_str(&text)?;
                            match input["model"].as_str() {
                                Some(name) => {
                                    let next_route = crate::gateway::routed(name).0;
                                    if next_route != route {
                                        route = next_route;
                                        self.binding = self.session_key.map(|session| format!("{route}:{session}"));
                                        self.gateway.reserve(self.binding.as_deref(), &self.account, &trace);
                                    }
                                }
                                None => input["model"] = model.as_str().into(),
                            }
                            refused.clear();
                            tries = Tries::default();
                            // The account that takes the turn counts as its first attempt.
                            self.gateway.admits(&mut tries, &self.account, &model, &trace);
                            reconnected = false;
                            trace.request(&input, Operation::WebSocket, crate::gateway::session_identity(self.headers, &input));
                            trace.edit(|record| record.stream = true);
                            body["model"] = model.as_str().into();
                            self.gateway.compacted_with(&self.account, body).await;
                            let attempt = trace.attempt(&self.account, &model, body);
                            attempt.headers(200, &HeaderMap::new());
                            let dispatch = self.gateway.dispatch(self.login);
                            turn = Some(Turn { trace, attempt, dispatch, restore: event.restore.take(), _busy: self.gateway.busy(&self.account) });
                            // A turn that continues an earlier response depends on this connection.
                            continues = body["type"] == "response.create" && !input["previous_response_id"].is_null();
                            request = Some(input.clone());
                            resend = (body["type"] == "response.create" && input["previous_response_id"].is_null())
                                .then(|| {
                                    // The reconnect prepares this event again, so it keeps the reasoning its
                                    // model name asked for.
                                    let thinking = input["model"].as_str().and_then(|name| crate::gateway::routed(name).1);
                                    if let Some(thinking) = thinking {
                                        crate::thinking::apply(Upstream::Responses, &mut input, thinking, &model);
                                    }
                                    input["model"] = model.as_str().into();
                                    input
                                });
                            // A new turn starts a fresh read deadline; mid-turn writes on an active turn do not.
                            // Reference: CLIProxyAPI 46c3467a.
                            idle.as_mut().reset(tokio::time::Instant::now() + IDLE_LIMIT);
                        } else {
                            resend = None;
                        }
                    }
                    active |= event.is_some();
                    let message = event.map_or_else(|| UpstreamMessage::text(text.as_str()), |event| UpstreamMessage::text(event.body.to_string()));
                    if let Err(error) = upstream.send(message).await {
                        if let Some(turn) = &turn { turn.fail(&error); }
                        return Err(Error::Transport(error));
                    }
                }
                // The frames held while the first turn started come before anything new.
                incoming = async {
                    match backlog.pop_front() {
                        Some(held) => held,
                        None => upstream.next().await,
                    }
                } => match incoming {
                    Some(Ok(UpstreamMessage::Text(text))) => {
                        idle.as_mut().reset(tokio::time::Instant::now() + IDLE_LIMIT);
                        let mut event = crate::sse::SseEvent { event: None, data: text.to_string() };
                        parser.normalize(&mut event)?;
                        let mut value = serde_json::from_str::<Value>(&event.data).unwrap_or_default();
                        if let Some(restore) = turn.as_ref().and_then(|t| t.restore.as_ref()) && restore(&mut value) {
                            event.data = value.to_string();
                        }
                        // An old connection refuses a new turn before it starts, so a new connection can take it.
                        if connection_limit(&value)
                            && !reconnected
                            && let Some(request) = &resend
                            && let Some(current) = &mut turn
                            && let Ok(Some(connected)) = self.connect(request, &model, &current.trace).await
                        {
                            tracing::info!(account = %self.account.id, "upstream WebSocket reached its age limit; reconnecting");
                            reconnected = true;
                            current.attempt.finish(Outcome::Refused);
                            current.attempt = connected.attempt;
                            current.dispatch = connected.dispatch;
                            current.restore = connected.restore;
                            (upstream, credentials) = (connected.upstream, connected.credentials);
                            let mut first = connected.first;
                            first["type"] = "response.create".into();
                            if let Err(error) = upstream.send(UpstreamMessage::text(first.to_string())).await {
                                current.fail(&error);
                                return Err(Error::Transport(error));
                            }
                            // The old connection's frames, such as its `response.created`, are not the client's to see.
                            (held, held_bytes, hold_until) = (Vec::new(), 0, None);
                            continue;
                        }
                        let kind = value["type"].as_str().map(String::from);
                        self.gateway.observe(&self.account, self.account.provider.usage_from_event(&value));
                        // Private Codex events were read for usage above. Only a client that uses them gets them.
                        if kind.as_deref().is_some_and(|kind| private_event(kind, codex_client)) {
                            sequence.withhold(&value);
                            continue;
                        }
                        if sequence.renumber(&mut value) {
                            event.data = value.to_string();
                        }
                        let end = parser.end_value(None, &value);
                        let failed = end == Some(End::Failed) || parser.failed_value(None, &value);
                        if let Some(turn) = &turn {
                            if !kind.as_deref().is_some_and(|kind| kind.ends_with(".delta")) {
                                turn.attempt.value(Upstream::Responses, &value);
                            }
                            if matches!(kind.as_deref(), Some("response.output_text.delta" | "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" | "response.function_call_arguments.delta" | "response.output_item.added")) { turn.attempt.output(); }
                        }
                        // A turn the account refused before the client saw any of it can start on another account.
                        let mut failure = failed.then(|| self.failure(&value)).flatten();
                        let overload = failure.as_ref().is_some_and(|(_, refused, _)| matches!(refused.status, 502 | 503))
                            && overloaded(&value);
                        let limited = failure.as_ref().is_some_and(|(_, refused, _)| refused.status == 429);
                        let mut already_handled = None;
                        if failed
                            && let Some(request) = &resend
                            && let Some(current) = &mut turn
                        {
                            match self.relocate(failure.take(), request, &route, &model, (&mut refused, &mut tries), current).await {
                                Relocation::Moved(started) => {
                                    let Started { relay, connected, backlog: moved } = *started;
                                    tracing::info!(from = %self.account.id, to = %relay.account.id, "turn refused before any output; moved to another account");
                                    current.attempt.error(
                                        crate::gateway::upstream_message(&crate::gateway::stream::event_error_value(&value))
                                            .as_deref()
                                            .unwrap_or("turn failed"),
                                    );
                                    current.attempt.finish(Outcome::Refused);
                                    current.attempt = connected.attempt;
                                    current.dispatch = connected.dispatch;
                            current.restore = connected.restore;
                                    current._busy = relay.gateway.busy(&relay.account);
                                    self = relay;
                                    (upstream, credentials, backlog) = (connected.upstream, connected.credentials, moved);
                                    parser = crate::formats::parser(Upstream::Responses);
                                    // The refusing account's frames are not the client's to see.
                                    (held, held_bytes, hold_until) = (Vec::new(), 0, None);
                                    idle.as_mut().reset(tokio::time::Instant::now() + IDLE_LIMIT);
                                    continue;
                                }
                                Relocation::Stayed { exhausted } => already_handled = Some(exhausted),
                            }
                        }
                        // A turn that continues an earlier response lives on this connection, so no other account can
                        // take it here. When another account could take the conversation, the client is told to
                        // reconnect and send it whole instead of being shown a refusal; nothing is replayed here, and
                        // output already sent stays the client's. Reference: CLIProxyAPI df35c451,
                        // replayPinnedAuthFailure, which closes with 1012 and sends no error frame.
                        if continues
                            && already_handled.is_none()
                            && failure.as_ref().is_some_and(|(_, refused, _)| {
                                refused.retryable && (matches!(refused.status, 401 | 429) || overload)
                            })
                        {
                            let exhausted = turn.as_ref().is_some_and(|t| self.turn_failed(failure.take(), &model, t.dispatch));
                            let writer = match &request {
                                Some(request) => self.gateway.compacted_on(self.binding.as_deref(), request).await,
                                None => None,
                            };
                            let tried = std::slice::from_ref(&self.account.id);
                            if matches!(self.gateway.pool_state(&route, writer.as_deref(), Operation::WebSocket, tried), PoolState::Open) {
                                if let Some(finished) = turn.take() {
                                    finished.attempt.error("turn failed on its connection; the client reconnects to replay it");
                                    finished.finish(Outcome::UpstreamError);
                                }
                                close(socket, REPLAY, "upstream requires HTTP replay").await;
                                return Ok(());
                            }
                            already_handled = Some(exhausted);
                        }
                        // Frames before the first output hold back, bounded as the first turn's are.
                        if resend.is_some()
                            && end.is_none()
                            && parser.holdable_value(None, &value)
                            && held.len() < BOOTSTRAP_EVENTS
                            && held_bytes + event.data.len() <= BOOTSTRAP_BYTES
                        {
                            held_bytes += event.data.len();
                            held.push(event.data);
                            hold_until.get_or_insert(tokio::time::Instant::now() + BOOTSTRAP_WAIT);
                            continue;
                        }
                        if end.is_some() {
                            active = false;
                        }
                        let exhausted = match already_handled {
                            Some(exhausted) => exhausted,
                            None => failed && turn.as_ref().is_some_and(|t| self.turn_failed(failure, &model, t.dispatch)),
                        };
                        let reason = failed.then(|| {
                            crate::gateway::upstream_message(&crate::gateway::stream::event_error_value(&value))
                                .unwrap_or_else(|| "turn failed".into())
                        });
                        if overload || limited {
                            // The wait the frame names is this account's. The pool's speaks for the client.
                            let writer = match &request {
                                Some(request) => self.gateway.compacted_on(self.binding.as_deref(), request).await,
                                None => None,
                            };
                            let mut value = value.clone();
                            if overload {
                                let mut tried = refused.clone();
                                tried.push(self.account.id.clone());
                                fit_pool_wait(self.gateway.pool_state(&route, writer.as_deref(), Operation::WebSocket, &tried), &mut value);
                                event.data = value.to_string();
                            } else if let Some((wait, _)) = self.gateway.pool_recovery(&route, writer.as_deref(), Operation::WebSocket)
                                && (crate::gateway::stream::fit_waits(&mut value, Some(wait))
                                    | crate::gateway::stream::fit_resets(&mut value, wait))
                            {
                                event.data = value.to_string();
                            }
                        }
                        // The client gets this turn's first frames now, so no other account takes the turn.
                        resend = None;
                        hold_until = None;
                        held_bytes = 0;
                        if !release(socket, &mut held).await {
                            return Ok(());
                        }
                        if socket.send(Message::Text(event.data.into())).await.is_err() {
                            // The client reconnects for its next turn and gets another account.
                            return Ok(());
                        }
                        if !active && let Some(finished) = turn.take() {
                            // Each turn the account serves clears its backoff and keeps the session on it, as each
                            // HTTP request does. A failed turn proves nothing. Reference: CLIProxyAPI
                            // SessionAffinitySelector.OnResult.
                            if !failed {
                                self.gateway.succeeded(&self.account, &model, self.binding.as_deref(), finished.dispatch);
                            }
                            if let Some(reason) = &reason {
                                finished.attempt.error(reason);
                            }
                            finished.finish(if failed {
                                Outcome::UpstreamError
                            } else {
                                match end {
                                    Some(End::Incomplete) => Outcome::Incomplete,
                                    _ => Outcome::Completed,
                                }
                            });
                        }
                        // An overloaded upstream ends the session, and the client backs off before it reconnects.
                        // Reference: CLIProxyAPI df35c451, writeResponsesWebsocketTerminalError.
                        if overload {
                            close(socket, BACKOFF, reason.as_deref().unwrap_or("upstream overloaded")).await;
                            return Ok(());
                        }
                        if exhausted { return Ok(()); }
                    }
                    Some(Ok(UpstreamMessage::Ping(bytes))) => {
                        // Upstream heartbeats prove the connection is alive during long silent turns.
                        // Reference: CLIProxyAPI 46c3467a.
                        if active {
                            idle.as_mut().reset(tokio::time::Instant::now() + IDLE_LIMIT);
                        }
                        upstream.send(UpstreamMessage::Pong(bytes)).await.map_err(Error::Transport)?;
                    }
                    Some(Ok(UpstreamMessage::Pong(_))) => {
                        if active {
                            idle.as_mut().reset(tokio::time::Instant::now() + IDLE_LIMIT);
                        }
                    }
                    Some(Ok(UpstreamMessage::Close(_))) | None if active => {
                        if let Some(turn) = &turn { turn.fail("upstream WebSocket closed before the turn completed"); }
                        let _ = release(socket, &mut held).await;
                        return Err(upstream_error("upstream WebSocket closed before the turn completed"));
                    }
                    Some(Ok(UpstreamMessage::Close(_))) | None => return Ok(()),
                    Some(Ok(UpstreamMessage::Binary(_))) => return Err(upstream_error("unexpected upstream binary event")),
                    Some(Err(error)) => {
                        if let Some(turn) = &turn { turn.fail(&error); }
                        let _ = release(socket, &mut held).await;
                        return Err(Error::Transport(error));
                    },
                },
            }
        }
    }

    /// Holds the first turn's frames until it has output or ends, as an HTTP stream does, so an account that refuses
    /// the turn before any output (a usage limit, capacity, a server error) is replaced by another without the client
    /// seeing it or its socket closing. After the turn is committed the frames go to the client and are never
    /// replayed. Reference: CLIProxyAPI 86a1aabf, which holds Codex bootstrap frames the same way.
    async fn bootstrap(&self, connected: &mut Connected, model: &str) -> Bootstrap {
        let refuse = |connected: &Connected, error: Error, held: &Backlog| {
            connected.attempt.error(&error);
            connected.attempt.finish(Outcome::Refused);
            let frames = held
                .iter()
                .filter_map(|held| match held {
                    Some(Ok(UpstreamMessage::Text(text))) => Some(text.to_string()),
                    _ => None,
                })
                .collect();
            Bootstrap::Refused { error, frames }
        };
        let mut held = Backlog::new();
        if let Err(error) =
            connected.upstream.send(UpstreamMessage::text(std::mem::take(&mut connected.first).to_string())).await
        {
            connected.attempt.error(&error);
            connected.attempt.finish(Outcome::TransportError);
            return Bootstrap::Refused { error: Error::Transport(error), frames: Vec::new() };
        }
        let parser = crate::formats::parser(Upstream::Responses);
        let stall_deadline = tokio::time::Instant::now() + STALL_WAIT;
        let mut hold_until = None;
        let mut bytes = 0;
        while held.len() <= BOOTSTRAP_EVENTS && bytes <= BOOTSTRAP_BYTES {
            let deadline = if held.is_empty() {
                stall_deadline
            } else {
                *hold_until.get_or_insert_with(|| tokio::time::Instant::now() + BOOTSTRAP_WAIT)
            };
            let Ok(next) = tokio::time::timeout_at(deadline, connected.upstream.next()).await else {
                if !held.is_empty() {
                    break;
                }
                // The upstream sent nothing, so the client has seen nothing and another account can take the turn,
                // as for an HTTP stream. Reference: CLIProxyAPI readStreamBootstrap, which moves to the next auth.
                let stalled = Refusal::stalled();
                let failure = self.account.provider.classify(stalled.status, &HeaderMap::new(), &stalled.body);
                let error = Error::Upstream {
                    status: failure.status,
                    message: stalled.message,
                    retry_after: failure.retry_after,
                };
                let (Attempt::Next(error) | Attempt::Stop(error)) =
                    self.gateway.failed(&self.account, connected.dispatch, model, &failure, error, self.alone);
                return refuse(connected, error, &held);
            };
            match next {
                Some(Ok(UpstreamMessage::Ping(payload))) => {
                    if let Err(error) = connected.upstream.send(UpstreamMessage::Pong(payload)).await {
                        held.push_back(Some(Err(error)));
                        break;
                    }
                }
                Some(Ok(UpstreamMessage::Pong(_))) => {}
                Some(Ok(UpstreamMessage::Text(text))) => {
                    bytes += text.len();
                    let value: Value = serde_json::from_str(&text).unwrap_or_default();
                    let end = parser.end_value(None, &value);
                    let failed = end == Some(End::Failed) || parser.failed_value(None, &value);
                    if failed && let Some(error) = self.refusal(&value, model, connected.dispatch) {
                        held.push_back(Some(Ok(UpstreamMessage::Text(text))));
                        return refuse(connected, error, &held);
                    }
                    let holdable = end.is_none() && parser.holdable_value(None, &value);
                    held.push_back(Some(Ok(UpstreamMessage::Text(text))));
                    if !holdable {
                        break;
                    }
                }
                // A pre-output close or transport error fails over to another account, as for an HTTP stream.
                Some(Ok(UpstreamMessage::Close(_))) | None | Some(Err(_)) => {
                    let message = match next {
                        Some(Err(error)) => error.to_string(),
                        _ => "upstream WebSocket closed before any output".into(),
                    };
                    let disconnected = Refusal::disconnected(&message);
                    let failure =
                        self.account.provider.classify(disconnected.status, &HeaderMap::new(), &disconnected.body);
                    let error = Error::Upstream {
                        status: failure.status,
                        message: disconnected.message,
                        retry_after: failure.retry_after,
                    };
                    let (Attempt::Next(error) | Attempt::Stop(error)) =
                        self.gateway.failed(&self.account, connected.dispatch, model, &failure, error, self.alone);
                    return refuse(connected, error, &Backlog::new());
                }
                // A frame the relay rejects (e.g. binary) is for the relay to report after the others.
                other => {
                    held.push_back(other);
                    break;
                }
            }
        }
        Bootstrap::Committed(held)
    }

    /// What a failed frame means for the account, as for an HTTP error. `None` when the frame is not a failure, or
    /// when it says the connection, not the account, is the problem.
    fn failure(&self, value: &Value) -> Option<(u16, crate::providers::Failure, Error)> {
        // An age limit is about the connection, not the account.
        if connection_limit(value) {
            return None;
        }
        let body = crate::gateway::stream::event_error_value(value);
        // The event's status, or else the one its error code implies, as for an HTTP stream.
        let mut parser = crate::formats::parser(Upstream::Responses);
        let mut events = Vec::new();
        parser.feed_value(None, value, &mut events);
        let status = events
            .iter()
            .find_map(|event| match event {
                crate::ir::Event::Error { status, .. } => Some(*status),
                _ => None,
            })
            .or_else(|| parser.failed_value(None, value).then_some(502))?;
        // A failed response with no error object says nothing about the account, unless the frame names a status or
        // ended empty-incomplete (synthesized 502).
        if body.is_null()
            && crate::formats::responses::frame_status(value).is_none()
            && value["type"] != "response.incomplete"
        {
            return None;
        }
        // The frame carries the headers of the response it stands for, such as the time to wait.
        let headers = crate::gateway::stream::event_headers(value);
        let failure = self.account.provider.classify(status, &headers, &body);
        let message = crate::gateway::upstream_message(&body).unwrap_or_else(|| {
            if value["type"] == "response.incomplete" {
                "upstream generation failed".into()
            } else {
                "turn failed".into()
            }
        });
        let error = Error::Upstream { status: failure.status, message, retry_after: failure.retry_after };
        Some((status, failure, error))
    }

    /// Cools the account for a first turn it refused before any output, and returns the error when another account
    /// should take the turn. A rejected token or a request every account would refuse is left to the relay.
    fn refusal(&self, value: &Value, model: &str, dispatch: super::routing::Dispatch) -> Option<Error> {
        let (status, failure, error) = self.failure(value)?;
        if status == 401 || !failure.retryable {
            return None;
        }
        match self.gateway.failed(&self.account, dispatch, model, &failure, error, self.alone) {
            Attempt::Next(error) => Some(error),
            Attempt::Stop(_) => None,
        }
    }

    /// Moves a turn the account refused before the client saw any of it to another account, which starts it as a
    /// first turn does, within the attempts `tries` has left for the turn. The refusing account cools down as for an HTTP error. A rejected token is not refreshed
    /// here: the account's next request does that, after a real 401 and never forced, since an imported login
    /// shares its refresh token with Codex. Nothing moves when the error is about the request, when no other
    /// account serves the model, or when every one of them refuses it too. Reference: CLIProxyAPI a8c9c8a4, which
    /// excludes the failed credential and fails a full `response.create` over in place while nothing has reached the
    /// client. Unlike it, this does not redeem banked resets to find an account.
    async fn relocate(
        &self,
        failure: Option<(u16, crate::providers::Failure, Error)>,
        request: &Value,
        route: &str,
        model: &str,
        (refused, tries): (&mut Vec<String>, &mut Tries),
        current: &Turn,
    ) -> Relocation<'a> {
        let trace = &current.trace;
        let dispatch = current.dispatch;
        let Some((status, failure, error)) = failure else {
            return Relocation::Stayed { exhausted: false };
        };
        if !failure.retryable {
            return Relocation::Stayed { exhausted: false };
        }
        let exhausted = if self.gateway.token_rejected(&self.account, status) {
            true
        } else {
            let _ = self.gateway.failed(&self.account, dispatch, model, &failure, error, self.alone);
            failure.scope == crate::providers::Scope::Account
        };
        refused.push(self.account.id.clone());
        let writer = self.gateway.compacted_on(self.binding.as_deref(), request).await;
        let candidates = self
            .gateway
            .candidates(route, self.binding.as_deref(), writer.as_deref(), Operation::WebSocket, trace)
            .unwrap_or_default()
            .into_iter()
            .filter(|account| !refused.contains(&account.id))
            .collect::<Vec<_>>();
        let candidates = self.gateway.for_images(candidates, crate::formats::responses::requests_images(request));
        if candidates.is_empty() {
            return Relocation::Stayed { exhausted };
        }
        trace.event("failover", json!({"account":self.account.id,"status":status}));
        let open = TurnOpen { body: request, model, binding: self.binding.as_deref(), midstream: true };
        match self.link().open(candidates, tries, open, trace).await {
            Opened::Ready(started) => Relocation::Moved(started),
            _ => Relocation::Stayed { exhausted },
        }
    }

    /// Cools the account for a failed turn, as for an HTTP error. Returns whether the whole account is unusable.
    fn turn_failed(
        &self,
        failure: Option<(u16, crate::providers::Failure, Error)>,
        model: &str,
        dispatch: super::routing::Dispatch,
    ) -> bool {
        let Some((status, failure, error)) = failure else { return false };
        // The session ends, and the client's next connection refreshes the token.
        if self.gateway.token_rejected(&self.account, status) {
            return true;
        }
        let _ = self.gateway.failed(&self.account, dispatch, model, &failure, error, self.alone);
        failure.retryable && failure.scope == crate::providers::Scope::Account
    }

    /// A client turn becomes a prepared upstream event. Other events pass through unchanged, as `None`.
    fn client_event(
        &self,
        text: &str,
        model: &mut String,
        credentials: &Credentials,
    ) -> Result<Option<PreparedRequest>> {
        let mut value: Value = serde_json::from_str(text)?;
        let kind = value["type"].clone();
        match kind.as_str() {
            Some("response.create" | "response.append") => {}
            Some(_) => return Ok(None),
            None => return Err(Error::InvalidRequest("WebSocket event requires a type".into())),
        }
        if !crate::gateway::still_authorized(&self.gateway.config(), self.headers) {
            return Err(Error::Authentication("client API key is no longer valid".into()));
        }
        if let Some(next) = value["model"].as_str() {
            // A later turn names its model as the first did, reasoning suffix and alias included.
            let (next, thinking) = crate::gateway::routed(next);
            let prefix = format!("{}/", self.account.provider.id());
            let next = next.strip_prefix(&prefix).unwrap_or(&next).to_string();
            if !self.gateway.serves(&self.account, &next) {
                return Err(Error::InvalidRequest("WebSocket model must use the selected provider".into()));
            }
            if let Some(thinking) = thinking {
                crate::thinking::apply(Upstream::Responses, &mut value, thinking, &next);
            }
            *model = next;
        }
        value["model"] = model.as_str().into();
        let mut prepared = self.prepare(value, model, credentials)?;
        prepared.body["type"] = kind;
        Ok(Some(prepared))
    }
}

/// A close code that tells the client to reconnect and send the turn again with its whole conversation.
const REPLAY: u16 = 1012;
/// A close code that tells the client to wait before it reconnects.
const BACKOFF: u16 = 1013;

/// Closes the client's socket with a code and reason, which a close frame holds to 123 bytes.
async fn close(socket: &mut WebSocket, code: u16, reason: &str) {
    let mut end = reason.len().min(123);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    let frame = axum::extract::ws::CloseFrame { code, reason: reason[..end].into() };
    let _ = socket.send(Message::Close(Some(frame))).await;
}

/// Whether a failed frame says the upstream is overloaded. Reference: CLIProxyAPI df35c451,
/// isResponsesWebsocketOverloadJSONBody.
fn overloaded(value: &Value) -> bool {
    [value, &value["error"], &value["body"]["error"], &value["response"]["error"]]
        .into_iter()
        .any(|error| error["type"] == "service_unavailable_error" || error["code"] == "server_is_overloaded")
}

/// Fits an overload frame's waits to the pool: none when an account the turn has not been to is ready, and the soonest
/// recovery when every account is cooling. Otherwise the frame keeps its own. Reference: CLIProxyAPI df35c451 and
/// 187dc5e6.
fn fit_pool_wait(state: PoolState, frame: &mut Value) {
    match state {
        PoolState::Open => drop(crate::gateway::stream::fit_waits(frame, None)),
        PoolState::Recovers(wait, _, summary) => {
            crate::gateway::stream::fit_waits(frame, Some(wait));
            crate::gateway::stream::append_blocking_summary(frame, &summary);
        }
        PoolState::Retried | PoolState::Stuck => {}
    }
}

/// Sends the held frames to the client in order. `false` when the client has gone.
async fn release(socket: &mut WebSocket, held: &mut Vec<String>) -> bool {
    for frame in held.drain(..) {
        if socket.send(Message::Text(frame.into())).await.is_err() {
            return false;
        }
    }
    true
}

type UpstreamSocket = wreq::ws::WebSocket;

/// Upstream frames read before the relay started, and how the stream ended if it did. The relay handles them first.
type Backlog = VecDeque<Option<std::result::Result<UpstreamMessage, wreq::Error>>>;

/// Where a refused turn went.
enum Relocation<'a> {
    /// Another account took it.
    Moved(Box<Started<'a>>),
    /// It stays on the refusing account; `exhausted` says whether the whole account is now unusable.
    Stayed { exhausted: bool },
}

/// How the first turn started.
enum Bootstrap {
    /// The turn has output, ended, or outlasted the hold. Its frames are relayed, and no other account takes it.
    Committed(Backlog),
    /// The account refused the turn before any output. `frames` are what it sent, for the client if no other account
    /// is left.
    Refused { error: Error, frames: Vec<String> },
}

/// A turn whose upstream sends nothing for this long has stalled. Codex uses the same limit for streams.
const IDLE_LIMIT: Duration = Duration::from_secs(300);

/// An open upstream socket, with the prepared first event and the number of its upgrade request.
struct Connected {
    upstream: UpstreamSocket,
    first: Value,
    credentials: Credentials,
    dispatch: super::routing::Dispatch,
    restore: Option<crate::providers::Restore>,
    attempt: AttemptTrace,
}

struct Turn {
    restore: Option<crate::providers::Restore>,
    trace: Trace,
    attempt: AttemptTrace,
    /// The turn's number from `dispatch()`, for the account's backoff when the turn succeeds.
    dispatch: super::routing::Dispatch,
    /// Counts the turn on the account while it runs. An idle connection is not a request in flight.
    _busy: crate::gateway::Busy,
}
impl Turn {
    fn fail(&self, message: impl std::fmt::Display) {
        self.attempt.error(message);
        self.finish(Outcome::UpstreamError);
    }

    fn finish(&self, outcome: Outcome) {
        self.attempt.terminal(outcome);
        self.trace.finish(outcome);
    }
}
impl Drop for Turn {
    fn drop(&mut self) {
        self.trace.finish(Outcome::ClientDisconnected);
    }
}

/// Whether an error event says the upstream connection is too old for another turn. Reference: CLIProxyAPI
/// isCodexWebsocketConnectionLimitError.
fn connection_limit(value: &Value) -> bool {
    value["type"] == "error"
        && [&value["error"]["code"], &value["error"]["type"], &value["body"]["error"]["code"], &value["code"]]
            .iter()
            .any(|code| *code == "websocket_connection_limit_reached")
}

fn upstream_error(message: &str) -> Error {
    Error::Upstream { status: 502, message: message.into(), retry_after: None }
}

async fn read(socket: &mut WebSocket) -> Result<Option<Value>> {
    while let Some(message) = socket.recv().await {
        match message {
            Ok(Message::Text(text)) => return Ok(Some(serde_json::from_str(&text)?)),
            Ok(Message::Ping(bytes)) => {
                let _ = socket.send(Message::Pong(bytes)).await;
            }
            Ok(Message::Pong(_)) => {}
            Ok(Message::Close(_)) | Err(_) => return Ok(None),
            Ok(Message::Binary(_)) => return Err(Error::InvalidRequest("Responses accepts text events".into())),
        }
    }
    Ok(None)
}

/// HTTP fallback keeps one turn in flight. Full duplex steering requires the native transport.
async fn fallback(
    gateway: &Arc<Gateway>,
    headers: &HeaderMap,
    socket: &mut WebSocket,
    mut body: Value,
    mut session: Option<String>,
    connection: &Trace,
    mut trace: Trace,
) -> Result<()> {
    // The caller recorded the first turn. Each later turn gets its own record.
    let next_turn = |body: &Value| {
        let trace = connection.child();
        let session = crate::gateway::session_identity(headers, body);
        trace.request(body, Operation::Generate, session.clone());
        (trace, session)
    };
    let mut model = body["model"].clone();
    loop {
        let _guard = crate::observability::RequestGuard(Some(trace.clone()));
        let fail = |error: Error| {
            trace.edit(|record| record.status = Some(error.status()));
            trace.finish(Outcome::Error);
            error
        };
        if !crate::gateway::still_authorized(&gateway.config(), headers) {
            return Err(fail(Error::Authentication("client API key is no longer valid".into())));
        }
        if body["type"] != "response.create" {
            return Err(fail(Error::InvalidRequest("HTTP fallback supports response.create events".into())));
        }
        if body["model"].is_null() {
            body["model"] = model.clone();
        } else {
            model = body["model"].clone();
        }
        body.as_object_mut()
            .ok_or_else(|| fail(Error::InvalidRequest("event must be an object".into())))?
            .remove("type");
        if body["generate"] == false {
            // Keyed as `execute` looks it up when the next turn continues from it.
            let routed_model = crate::gateway::routed(
                body["model"].as_str().ok_or_else(|| fail(Error::InvalidRequest("prewarm requires a model".into())))?,
            )
            .0;
            let scope = session.clone().unwrap_or_default();
            gateway
                .history
                .lock()
                .map_err(|_| fail(Error::Configuration("response history is unavailable".into())))?
                .resolve(&mut body, &scope, &routed_model)
                .map_err(fail)?;
            let response = json!({"id":format!("resp_{}",uuid::Uuid::new_v4()),"object":"response","status":"completed","model":routed_model,"output":[],"usage":{"input_tokens":0,"output_tokens":0,"total_tokens":0}});
            crate::history::Capture {
                history: gateway.history.clone(),
                scope,
                model: routed_model,
                input: Arc::new(crate::history::input(&body).map_err(fail)?),
            }
            .save(&response);
            for kind in ["response.created", "response.completed"] {
                if socket
                    .send(Message::Text(json!({"type":kind,"response":response}).to_string().into()))
                    .await
                    .is_err()
                {
                    trace.finish(Outcome::ClientDisconnected);
                    return Ok(());
                }
            }
            trace.finish(Outcome::Completed);
            let Some(next) = read(socket).await? else { return Ok(()) };
            body = next;
            (trace, session) = next_turn(&body);
            continue;
        }
        body["stream"] = true.into();
        let response = gateway
            .execute(Format::Responses, headers.clone(), body, Operation::Generate, session.clone(), &trace)
            .await
            .map_err(fail)?;
        let is_json = response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|ct| ct.starts_with("application/json"));
        let mut stream = response.into_body().into_data_stream();
        if is_json {
            let mut bytes = Vec::new();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|_| {
                    fail(Error::Upstream {
                        status: 502,
                        message: "HTTP fallback disconnected".into(),
                        retry_after: None,
                    })
                })?;
                bytes.extend_from_slice(&chunk);
            }
            if !bytes.is_empty() {
                let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
                    fail(Error::Upstream {
                        status: 502,
                        message: "HTTP fallback returned invalid JSON".into(),
                        retry_after: None,
                    })
                })?;
                let frames = if value["type"].is_string() {
                    vec![value]
                } else {
                    let mut started = value.clone();
                    started["status"] = "in_progress".into();
                    started["output"] = json!([]);
                    let items = value["output"].as_array().cloned().unwrap_or_default();
                    let terminal = match value["status"].as_str() {
                        Some("failed") => "response.failed",
                        Some("incomplete") => "response.incomplete",
                        _ => "response.completed",
                    };
                    let mut frames = Vec::with_capacity(items.len() * 2 + 3);
                    frames.push(json!({"type":"response.created","response":started}));
                    frames.push(json!({"type":"response.in_progress","response":started}));
                    for (index, item) in items.into_iter().enumerate() {
                        frames.push(json!({"type":"response.output_item.added","output_index":index,"item":item}));
                        frames.push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
                    }
                    frames.push(json!({"type":terminal,"response":value}));
                    frames
                };
                for frame in frames {
                    if socket.send(Message::Text(frame.to_string().into())).await.is_err() {
                        trace.finish(Outcome::ClientDisconnected);
                        return Ok(());
                    }
                }
            }
        } else {
            let mut decoder = crate::sse::SseDecoder::default();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|_| {
                    fail(Error::Upstream {
                        status: 502,
                        message: "HTTP fallback disconnected".into(),
                        retry_after: None,
                    })
                })?;
                for event in decoder.push(&chunk) {
                    if !event.data.is_empty()
                        && event.data != "[DONE]"
                        && socket.send(Message::Text(event.data.into())).await.is_err()
                    {
                        trace.finish(Outcome::ClientDisconnected);
                        return Ok(());
                    }
                }
            }
            for event in decoder.finish() {
                if !event.data.is_empty()
                    && event.data != "[DONE]"
                    && socket.send(Message::Text(event.data.into())).await.is_err()
                {
                    trace.finish(Outcome::ClientDisconnected);
                    return Ok(());
                }
            }
        }
        trace.body_finished();
        let Some(next) = read(socket).await? else { return Ok(()) };
        body = next;
        (trace, session) = next_turn(&body);
    }
}
