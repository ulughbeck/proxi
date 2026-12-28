//! The Responses WebSocket: a native relay across turns, pauses, and upstream connection limits, and the HTTP
//! fallback when the upstream has no WebSocket endpoint.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use common::{chatgpt, connect, connect_with, gateway, next_event, send_event, serve, start, until_done};
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct Sockets {
    connections: Arc<AtomicUsize>,
    /// Each turn's connection number and input.
    turns: Arc<std::sync::Mutex<Vec<(usize, Value)>>>,
    /// Each turn's reasoning effort.
    efforts: Arc<std::sync::Mutex<Vec<Value>>>,
    /// The credentials each relayed event arrived with.
    tokens: Arc<std::sync::Mutex<Vec<String>>>,
    /// What `scripted` answers each turn with, by credentials, instead of saying hello.
    script: Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<Value>>>>,
}

impl Sockets {
    fn script(&self, token: &str, events: Vec<Value>) {
        self.script.lock().unwrap().insert(format!("Bearer {token}"), events);
    }

    fn tokens(&self) -> Vec<String> {
        self.tokens.lock().unwrap().clone()
    }
}

/// Answers every turn at once with its input as the output, which only the item carries: the completion lists no
/// output. The first connection refuses an `expire` turn as too old.
async fn answer(State(sockets): State<Sockets>, ws: WebSocketUpgrade) -> Response {
    let connection = sockets.connections.fetch_add(1, Ordering::SeqCst);
    ws.on_upgrade(move |mut socket| async move {
        while let Some(Ok(Message::Text(text))) = socket.recv().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            let input = request["input"][0]["content"][0]["text"].clone();
            sockets.turns.lock().unwrap().push((connection, input.clone()));
            sockets.efforts.lock().unwrap().push(request["reasoning"]["effort"].clone());
            let events = if connection == 0 && input == "expire" {
                vec![json!({"type":"error","status":400,"error":{"type":"invalid_request_error",
                    "code":"websocket_connection_limit_reached",
                    "message":"Responses websocket connection limit reached (60 minutes). Create a new websocket connection to continue."}})]
            } else {
                vec![
                    json!({"type":"response.created","response":{"id":"resp_ws"}}),
                    json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":input}]}}),
                    json!({"type":"response.completed","response":{"id":"resp_ws","status":"completed","output":[]}}),
                ]
            };
            for event in events {
                if socket.send(Message::Text(event.to_string().into())).await.is_err() {
                    return;
                }
            }
        }
    })
}

/// Echoes every event it is sent. The `limited` account's upgrade is rate limited.
async fn echo(State(sockets): State<Sockets>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    let token = headers.get("authorization").and_then(|value| value.to_str().ok()).unwrap_or_default().to_string();
    if token == "Bearer limited" {
        return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "60")]).into_response();
    }
    ws.on_upgrade(move |mut socket| async move {
        while let Some(Ok(Message::Text(text))) = socket.recv().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            sockets.tokens.lock().unwrap().push(token.clone());
            let event = json!({"type":"echo","request":request});
            if socket.send(Message::Text(event.to_string().into())).await.is_err() {
                break;
            }
        }
    })
}

/// Answers each turn with the events scripted for its credentials, or else a short answer.
async fn scripted(State(sockets): State<Sockets>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    let token = headers.get("authorization").and_then(|value| value.to_str().ok()).unwrap_or_default().to_string();
    ws.on_upgrade(move |mut socket| async move {
        while let Some(Ok(Message::Text(_))) = socket.recv().await {
            sockets.tokens.lock().unwrap().push(token.clone());
            let events = sockets.script.lock().unwrap().get(&token).cloned().unwrap_or_else(|| hello(&token));
            for event in events {
                if socket.send(Message::Text(event.to_string().into())).await.is_err() {
                    return;
                }
            }
        }
    })
}

fn hello(token: &str) -> Vec<Value> {
    vec![
        json!({"type":"response.created","response":{"id":"resp_ws"}}),
        json!({"type":"response.output_text.delta","output_index":0,"delta":token}),
        json!({"type":"response.completed","response":{"id":"resp_ws","status":"completed","output":[]}}),
    ]
}

/// A proxy whose accounts are served by a WebSocket upstream answering with `handler`.
async fn proxy<H, T>(
    sockets: &Sockets,
    handler: H,
    tokens: &[&str],
    config: &str,
) -> (common::Server, common::Server, tempfile::TempDir)
where
    H: axum::handler::Handler<T, Sockets>,
    T: 'static,
{
    let upstream = serve(Router::new().route("/responses", get(handler)).with_state(sockets.clone())).await;
    let accounts = tokens.iter().map(|token| ("openai-oauth", *token)).collect::<Vec<_>>();
    let (gateway, dir) = gateway(&upstream, &accounts, config);
    let proxy = serve(gateway.router()).await;
    (upstream, proxy, dir)
}

/// Sends a turn and returns the events up to its end.
async fn turn(ws: &mut wreq::ws::WebSocket, input: &str) -> Vec<Value> {
    send_event(ws, json!({"type":"response.create","model":"gpt-5.4","input":input})).await;
    until_done(ws).await
}

#[tokio::test]
async fn native_websocket_relays_append_while_a_turn_is_active_and_replaces_credentials() {
    let sockets = Sockets::default();
    let config = "[keys]\nprimary = \"client-key\"\n";
    let (_upstream, proxy, _dir) = proxy(&sockets, echo, &["ready"], config).await;
    let mut ws = connect_with(&proxy, Some("client-key")).await;
    send_event(
        &mut ws,
        json!({"type":"response.create","model":"openai-oauth/gpt-5.4","input":"question","generate":false}),
    )
    .await;
    let event = next_event(&mut ws).await;
    assert_eq!(event["request"]["model"], "gpt-5.4");
    assert_eq!(event["request"]["generate"], false);
    send_event(&mut ws, json!({"type":"response.append","previous_response_id":"resp_live","input":[]})).await;
    let event = next_event(&mut ws).await;
    assert_eq!(event["request"]["type"], "response.append");
    assert_eq!(event["request"]["previous_response_id"], "resp_live");
    assert_eq!(sockets.tokens.lock().unwrap()[0], "Bearer ready");
}

#[tokio::test]
async fn a_client_key_removed_from_the_settings_ends_an_open_websocket() {
    let sockets = Sockets::default();
    let upstream = serve(Router::new().route("/responses", get(answer)).with_state(sockets.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    let store = common::store(&dir);
    store.insert("openai-oauth", common::credentials("ready"), Some("ready")).unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[keys]\nprimary = \"client-key\"\n").unwrap();
    let config = proxi::config::Config::load(&path).unwrap();
    let settings = proxi::Settings { config, config_path: Some(path.clone()), ..proxi::Settings::default() };
    let gateway = proxi::Gateway::load(common::registry(&upstream.url), store, settings).unwrap();
    let proxy = serve(gateway.router()).await;
    let mut ws = connect_with(&proxy, Some("client-key")).await;
    assert_eq!(turn(&mut ws, "first turn").await.last().unwrap()["type"], "response.completed");

    std::fs::write(&path, "[keys]\nreplacement = \"another-client-key\"\n").unwrap();
    gateway.reload_config();
    let events = turn(&mut ws, "second turn").await;
    let error = events.last().unwrap();
    assert_eq!(error["type"], "error", "{events:?}");
    assert_eq!(error["status"], 401);
}

#[tokio::test]
async fn native_websocket_rebuilds_terminal_output_for_each_turn() {
    let sockets = Sockets::default();
    let (_upstream, proxy, _dir) = proxy(&sockets, answer, &["ready"], "").await;
    let mut ws = connect(&proxy).await;
    for input in ["first turn", "second turn"] {
        let events = turn(&mut ws, input).await;
        let completed = events.last().unwrap();
        assert_eq!(completed["type"], "response.completed", "{events:?}");
        assert_eq!(completed["response"]["output"][0]["content"][0]["text"], input);
    }
}

#[tokio::test]
async fn a_rate_limited_websocket_upgrade_fails_over_and_cools_the_account() {
    let sockets = Sockets::default();
    let (_upstream, proxy, _dir) = proxy(&sockets, echo, &["limited", "ready"], "").await;
    for _ in 0..2 {
        let mut ws = connect(&proxy).await;
        send_event(&mut ws, json!({"type":"response.create","model":"gpt-5.4","input":"question"})).await;
        assert_eq!(next_event(&mut ws).await["type"], "echo");
    }
    let tokens = sockets.tokens.lock().unwrap().clone();
    assert_eq!(tokens, ["Bearer ready", "Bearer ready"]);
}

#[tokio::test]
async fn a_refused_websocket_names_the_kind_of_error_and_the_wait() {
    let sockets = Sockets::default();
    let (_upstream, proxy, _dir) = proxy(&sockets, echo, &["limited"], "").await;
    let mut ws = connect(&proxy).await;
    send_event(&mut ws, json!({"type":"response.create","model":"gpt-5.4","input":"question"})).await;
    let error = next_event(&mut ws).await;
    assert_eq!(error["type"], "error");
    assert_eq!(error["status"], 429);
    assert_eq!(error["error"]["type"], "rate_limit_exceeded");
    assert_eq!(error["headers"]["retry-after"], "60");
}

#[tokio::test]
async fn an_account_silent_after_the_first_turn_gives_way_to_another() {
    let sockets = Sockets::default();
    sockets.script("idle", vec![]);
    let (_upstream, proxy, _dir) = proxy(&sockets, scripted, &["idle", "ready"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    send_event(&mut ws, json!({"type":"response.create","model":"gpt-5.4","input":"question"})).await;
    while sockets.tokens().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Longer than an upstream may stay silent after it takes a turn.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(121)).await;
    tokio::time::resume();
    let events = until_done(&mut ws).await;
    assert_eq!(events[1]["delta"], "Bearer ready", "{events:?}");
    assert_eq!(sockets.tokens(), ["Bearer idle", "Bearer ready"]);
}

#[tokio::test]
async fn a_turn_after_a_long_pause_gets_a_fresh_idle_deadline() {
    let sockets = Sockets::default();
    let (_upstream, proxy, _dir) = proxy(&sockets, answer, &["ready"], "").await;
    let mut ws = connect(&proxy).await;
    assert_eq!(turn(&mut ws, "first").await.last().unwrap()["type"], "response.completed");
    // Longer than the idle limit for a turn passes with no turn running.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(600)).await;
    tokio::time::resume();
    let events = turn(&mut ws, "second").await;
    assert_eq!(events.last().unwrap()["type"], "response.completed", "{events:?}");
}

#[tokio::test]
async fn an_upstream_connection_limit_reconnects_and_sends_the_turn_again() {
    let sockets = Sockets::default();
    let (_upstream, proxy, _dir) = proxy(&sockets, answer, &["ready"], "").await;
    let mut ws = connect(&proxy).await;
    assert_eq!(turn(&mut ws, "first").await.last().unwrap()["type"], "response.completed");
    let events = turn(&mut ws, "expire").await;
    assert_eq!(events.last().unwrap()["type"], "response.completed", "{events:?}");
    assert!(events.iter().all(|event| event["type"] != "error"), "{events:?}");
    assert_eq!(turn(&mut ws, "third").await.last().unwrap()["type"], "response.completed");
    let turns = sockets.turns.lock().unwrap().clone();
    assert_eq!(
        turns,
        [(0, json!("first")), (0, json!("expire")), (1, json!("expire")), (1, json!("third"))],
        "{turns:?}"
    );
}

#[tokio::test]
async fn a_turn_sent_again_after_a_connection_limit_keeps_its_reasoning_suffix() {
    let sockets = Sockets::default();
    let (_upstream, proxy, _dir) = proxy(&sockets, answer, &["ready"], "").await;
    let mut ws = connect(&proxy).await;
    assert_eq!(turn(&mut ws, "first").await.last().unwrap()["type"], "response.completed");
    send_event(&mut ws, json!({"type":"response.create","model":"gpt-5.4(high)","input":"expire"})).await;
    assert_eq!(until_done(&mut ws).await.last().unwrap()["type"], "response.completed");
    assert_eq!(*sockets.efforts.lock().unwrap(), [Value::Null, json!("high"), json!("high")]);
}

#[tokio::test]
async fn websocket_falls_back_to_http_and_uses_local_response_history() {
    let upstream = start(vec![("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let proxy = serve(gateway.router()).await;
    let mut ws = connect(&proxy).await;
    for body in [
        json!({"type":"response.create","model":"gpt-5.4","input":"first"}),
        json!({"type":"response.create","previous_response_id":"resp-1","input":"next"}),
    ] {
        send_event(&mut ws, body).await;
        let events = until_done(&mut ws).await;
        assert_eq!(events.last().unwrap()["type"], "response.completed", "{events:?}");
    }
    let received = upstream.received();
    assert_eq!(received.len(), 2);
    assert_eq!(received[1].body["input"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn websocket_fallback_prewarm_does_not_start_generation() {
    let upstream = start(vec![("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let proxy = serve(gateway.router()).await;
    let mut ws = connect(&proxy).await;
    send_event(&mut ws, json!({"type":"response.create","model":"gpt-5.4","input":"cached prefix","generate":false}))
        .await;
    let events = until_done(&mut ws).await;
    let completed = events.last().unwrap();
    assert_eq!(completed["type"], "response.completed", "{events:?}");
    let id = completed["response"]["id"].as_str().unwrap().to_string();
    assert!(upstream.received().is_empty());
    send_event(&mut ws, json!({"type":"response.create","previous_response_id":id,"input":"next"})).await;
    let events = until_done(&mut ws).await;
    assert_eq!(events.last().unwrap()["type"], "response.completed", "{events:?}");
    let received = upstream.received();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].body["input"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_later_websocket_turn_naming_a_reasoning_suffix_gets_that_effort() {
    let sockets = Sockets::default();
    let (_upstream, proxy, _dir) = proxy(&sockets, echo, &["ready"], "").await;
    let mut ws = connect(&proxy).await;
    for _ in 0..2 {
        send_event(&mut ws, json!({"type":"response.create","model":"gpt-5.4(high)","input":"question"})).await;
        let event = next_event(&mut ws).await;
        assert_eq!(event["request"]["model"], "gpt-5.4");
        assert_eq!(event["request"]["reasoning"]["effort"], "high", "{event}");
    }
}

#[tokio::test]
async fn a_fallback_prewarm_named_with_a_reasoning_suffix_is_continued_from() {
    let upstream = start(vec![("ready", chatgpt())]).await;
    let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    let proxy = serve(gateway.router()).await;
    let mut ws = connect(&proxy).await;
    send_event(
        &mut ws,
        json!({"type":"response.create","model":"gpt-5.4(high)","input":"cached prefix","generate":false}),
    )
    .await;
    let events = until_done(&mut ws).await;
    let id = events.last().unwrap()["response"]["id"].as_str().unwrap().to_string();
    send_event(&mut ws, json!({"type":"response.create","previous_response_id":id,"input":"next"})).await;
    let events = until_done(&mut ws).await;
    assert_eq!(events.last().unwrap()["type"], "response.completed", "{events:?}");
}

const FILL_FIRST: &str = "[routing]\nstrategy = \"fill-first\"\n";

/// Refusals as the Codex backend reports them: a usage limit or transient capacity, in a WebSocket error frame with
/// the error nested in its body or not, and in a failed response.
fn refusals() -> Vec<Vec<Value>> {
    let limit =
        json!({"type":"usage_limit_reached","message":"The usage limit has been reached","resets_in_seconds":7200});
    let turns = json!({"code":"turn_rate_limit_exceeded","message":"The service is at capacity for this turn."});
    vec![
        vec![json!({"type":"error","status":429,"error":limit})],
        vec![
            json!({"type":"error","status":429,"body":{"error":limit},"headers":{"x-codex-primary-used-percent":"100"}}),
        ],
        vec![
            json!({"type":"response.created","response":{"id":"resp_ws"}}),
            json!({"type":"response.failed","response":{"id":"resp_ws","status":"failed","error":limit}}),
        ],
        vec![json!({"type":"error","status":429,"body":{"error":turns},"headers":{"retry-after":"30"}})],
        // The code alone says it is a rate limit.
        vec![
            json!({"type":"error","body":{"error":{"code":"model_at_capacity","message":"Selected model is at capacity."}}}),
        ],
        vec![
            json!({"type":"response.created","response":{"id":"resp_ws"}}),
            json!({"type":"response.failed","response":{"id":"resp_ws","status":"failed","error":turns}}),
        ],
    ]
}

#[tokio::test]
async fn a_first_turn_refused_before_any_output_moves_to_another_account_on_the_same_socket() {
    for refusal in refusals() {
        let sockets = Sockets::default();
        sockets.script("limited", refusal.clone());
        let (_upstream, proxy, _dir) = proxy(&sockets, scripted, &["limited", "ready"], FILL_FIRST).await;
        let mut ws = connect(&proxy).await;
        let events = turn(&mut ws, "question").await;
        // The client sees only the account that answered, and its socket stays open for the next turn.
        let kinds = events.iter().map(|event| event["type"].as_str().unwrap()).collect::<Vec<_>>();
        assert_eq!(kinds, ["response.created", "response.output_text.delta", "response.completed"], "{refusal:?}");
        assert_eq!(events[1]["delta"], "Bearer ready");
        assert_eq!(turn(&mut ws, "next").await.last().unwrap()["type"], "response.completed");
        // The refused account rests, so the next connection goes straight to the other one.
        let mut other = connect(&proxy).await;
        assert_eq!(turn(&mut other, "again").await.last().unwrap()["type"], "response.completed");
        assert_eq!(sockets.tokens(), ["Bearer limited", "Bearer ready", "Bearer ready", "Bearer ready"], "{refusal:?}");
    }
}

#[tokio::test]
async fn a_turn_refused_after_output_began_is_not_tried_on_another_account() {
    let sockets = Sockets::default();
    let error = json!({"type":"error","status":429,"error":{"type":"usage_limit_reached","message":"limit"}});
    sockets.script(
        "limited",
        vec![
            json!({"type":"response.created","response":{"id":"resp_ws"}}),
            json!({"type":"response.output_text.delta","output_index":0,"delta":"partial"}),
            error,
        ],
    );
    let (_upstream, proxy, _dir) = proxy(&sockets, scripted, &["limited", "ready"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    let events = turn(&mut ws, "question").await;
    let kinds = events.iter().map(|event| event["type"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(kinds, ["response.created", "response.output_text.delta", "error"]);
    assert_eq!(sockets.tokens(), ["Bearer limited"]);
}

#[tokio::test]
async fn the_last_account_to_refuse_a_first_turn_gets_its_error_to_the_client() {
    let sockets = Sockets::default();
    sockets.script("limited", refusals().remove(1));
    let (_upstream, proxy, _dir) = proxy(&sockets, scripted, &["limited"], "").await;
    let mut ws = connect(&proxy).await;
    let events = turn(&mut ws, "question").await;
    let error = events.last().unwrap();
    assert_eq!(error["type"], "error", "{events:?}");
    assert_eq!(error["status"], 429);
    assert_eq!(error["body"]["error"]["type"], "usage_limit_reached");
}

#[tokio::test]
async fn private_codex_events_on_a_websocket_reach_only_codex_clients() {
    let private = ["codex.rate_limits", "codex.response.metadata", "response.metadata"];
    let never = ["responsesapi.websocket_timing", "response.subscription_usage"];
    let sockets = Sockets::default();
    let mut events = hello("Bearer ready");
    for (position, kind) in private.iter().chain(&never).enumerate() {
        events.insert(1 + position, json!({"type":kind,"metadata":{}}));
    }
    sockets.script("ready", events);
    let (_upstream, proxy, _dir) = proxy(&sockets, scripted, &["ready"], "").await;
    for codex in [false, true] {
        let mut request = proxi::gateway::http_client()
            .unwrap()
            .websocket(format!("{}/v1/responses", proxy.url.replace("http://", "ws://")));
        if codex {
            request = request.header("originator", "codex_cli_rs");
        }
        let mut ws = request.send().await.unwrap().into_websocket().await.unwrap();
        let kinds = turn(&mut ws, "question")
            .await
            .iter()
            .map(|event| event["type"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        for kind in never {
            assert!(!kinds.contains(&kind.to_string()), "codex {codex} got {kind}: {kinds:?}");
        }
        for kind in private {
            assert_eq!(kinds.contains(&kind.to_string()), codex, "codex {codex} and {kind}: {kinds:?}");
        }
    }
}

#[tokio::test]
async fn a_websocket_closed_before_output_fails_over_to_another_account() {
    async fn drop_first(State(sockets): State<Sockets>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
        let token = headers.get("authorization").and_then(|value| value.to_str().ok()).unwrap_or_default().to_string();
        ws.on_upgrade(move |mut socket| async move {
            while let Some(Ok(Message::Text(_))) = socket.recv().await {
                sockets.tokens.lock().unwrap().push(token.clone());
                if token == "Bearer dropped" {
                    let _ = socket
                        .send(Message::Text(
                            json!({"type":"response.created","response":{"id":"resp_drop"}}).to_string().into(),
                        ))
                        .await;
                    let _ = socket.send(Message::Close(None)).await;
                    return;
                }
                for event in hello(&token) {
                    if socket.send(Message::Text(event.to_string().into())).await.is_err() {
                        return;
                    }
                }
            }
        })
    }
    let sockets = Sockets::default();
    let (_upstream, proxy, _dir) = proxy(&sockets, drop_first, &["dropped", "ready"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    let events = turn(&mut ws, "question").await;
    let completed = events.last().unwrap();
    assert_eq!(completed["type"], "response.completed", "{events:?}");
    assert_eq!(sockets.tokens(), ["Bearer dropped", "Bearer ready"]);
}

#[tokio::test]
async fn withheld_private_events_leave_no_gap_in_a_websocket_turns_sequence_numbers() {
    let sockets = Sockets::default();
    let mut events = hello("Bearer ready");
    events.insert(1, json!({"type":"codex.rate_limits"}));
    for (number, event) in events.iter_mut().enumerate() {
        event["sequence_number"] = number.into();
    }
    sockets.script("ready", events);
    let (_upstream, proxy, _dir) = proxy(&sockets, scripted, &["ready"], "").await;
    let mut ws = connect(&proxy).await;
    for _ in 0..2 {
        let numbers = turn(&mut ws, "question")
            .await
            .iter()
            .map(|event| event["sequence_number"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(numbers, [0, 1, 2]);
    }
}

#[tokio::test]
async fn a_refused_websocket_turn_names_the_pools_soonest_reset() {
    let limit = |seconds: u64, late: bool| {
        let error = json!({"type":"usage_limit_reached","message":"limit","resets_in_seconds":seconds,"resets_at":1});
        let mut events =
            vec![json!({"type":"response.created","response":{"id":"resp_ws"}}), json!({"type":"codex.rate_limits"})];
        if late {
            events.push(json!({"type":"response.output_text.delta","output_index":0,"delta":"partial"}));
        }
        events.push(json!({"type":"error","status":429,"error":error}));
        events
    };
    // The second account refuses before any output or after some. Either way the first is back sooner.
    for late in [false, true] {
        let sockets = Sockets::default();
        sockets.script("a-soon", limit(600, false));
        sockets.script("b-later", limit(7200, late));
        let (_upstream, proxy, _dir) = proxy(&sockets, scripted, &["a-soon", "b-later"], FILL_FIRST).await;
        let mut ws = connect(&proxy).await;
        let events = turn(&mut ws, "question").await;
        assert_eq!(sockets.tokens(), ["Bearer a-soon", "Bearer b-later"], "late {late}");
        assert!(!events.iter().any(|event| event["type"] == "codex.rate_limits"), "late {late}: {events:?}");
        let error = &events.last().unwrap()["error"];
        assert!((590..=601).contains(&error["resets_in_seconds"].as_u64().unwrap()), "late {late}: {events:?}");
        let wait = error["resets_at"].as_i64().unwrap() - chrono::Utc::now().timestamp();
        assert!((585..=601).contains(&wait), "late {late}: {events:?}");
    }
}
