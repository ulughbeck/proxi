//! A Codex Responses WebSocket turn that its account refuses before the client sees any of it moves to another
//! account on the same socket, and Codex request fields that depend on the account's models are fitted to them. A
//! refusal no account takes ends the socket with the close code that tells the client how to come back.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::get;
use common::{call, connect, gateway, next_event, reply, send_event, serve, sse, start, start_with, until_done};
use serde_json::{Value, json};

const FILL_FIRST: &str = "[routing]\nstrategy = \"fill-first\"\n";

#[derive(Clone, Default)]
struct Upstream {
    /// What each account answers its turns with, in order. An account with none left says hello.
    script: Arc<Mutex<HashMap<String, Vec<Vec<Value>>>>>,
    /// The account and request of every turn.
    turns: Arc<Mutex<Vec<(String, Value)>>>,
    /// How many times a login was refreshed.
    refreshes: Arc<std::sync::atomic::AtomicUsize>,
}

impl Upstream {
    fn script(&self, token: &str, turns: Vec<Vec<Value>>) {
        self.script.lock().unwrap().insert(format!("Bearer {token}"), turns);
    }

    fn accounts(&self) -> Vec<String> {
        self.turns.lock().unwrap().iter().map(|(account, _)| account.clone()).collect()
    }
}

async fn scripted(State(upstream): State<Upstream>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    let token = headers.get("authorization").and_then(|value| value.to_str().ok()).unwrap_or_default().to_string();
    ws.on_upgrade(move |mut socket| async move {
        while let Some(Ok(Message::Text(text))) = socket.recv().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            upstream.turns.lock().unwrap().push((token.clone(), request));
            let events = {
                let mut script = upstream.script.lock().unwrap();
                match script.get_mut(&token) {
                    Some(turns) if !turns.is_empty() => turns.remove(0),
                    _ => hello(&token),
                }
            };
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

fn limit() -> Vec<Value> {
    vec![
        json!({"type":"error","status":429,"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","resets_in_seconds":7200}}),
    ]
}

/// The Codex model list: one model that reasons at three levels, and none that says nothing about it.
fn models() -> Router {
    Router::new().route(
        "/models",
        get(|| async {
            axum::Json(json!({"models":[
                {"slug":"gpt-effort-probe","supported_reasoning_levels":[{"effort":"low"},{"effort":"medium"},{"effort":"high"}]},
            ]}))
        }),
    )
}

async fn proxy(
    upstream: &Upstream,
    tokens: &[&str],
    config: &str,
) -> (common::Server, common::Server, tempfile::TempDir) {
    let router = Router::new()
        .route("/responses", get(scripted))
        .route(
            "/token",
            axum::routing::post(|State(upstream): State<Upstream>| async move {
                upstream.refreshes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                StatusCode::BAD_REQUEST
            }),
        )
        .with_state(upstream.clone());
    let server = serve(router.merge(models())).await;
    let accounts = tokens.iter().map(|token| ("openai-oauth", *token)).collect::<Vec<_>>();
    let (gateway, dir) = gateway(&server, &accounts, config);
    assert!(gateway.refresh_models().await.is_empty());
    let proxy = serve(gateway.router()).await;
    (server, proxy, dir)
}

async fn turn(ws: &mut wreq::ws::WebSocket, event: Value) -> Vec<Value> {
    send_event(ws, event).await;
    until_done(ws).await
}

fn create(input: &str) -> Value {
    json!({"type":"response.create","model":"gpt-5.4","input":input})
}

fn kinds(events: &[Value]) -> Vec<&str> {
    events.iter().map(|event| event["type"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn a_later_turn_refused_before_any_output_moves_to_another_account_on_the_same_socket() {
    let upstream = Upstream::default();
    upstream.script("a", vec![hello("a"), limit()]);
    let (_server, proxy, _dir) = proxy(&upstream, &["a", "b"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    assert_eq!(turn(&mut ws, create("first")).await[1]["delta"], "a");
    // The client sees only the account that answered.
    let events = turn(&mut ws, create("second")).await;
    assert_eq!(kinds(&events), ["response.created", "response.output_text.delta", "response.completed"]);
    assert_eq!(events[1]["delta"], "Bearer b");
    // The socket stays on the new account.
    assert_eq!(turn(&mut ws, create("third")).await[1]["delta"], "Bearer b");
    assert_eq!(upstream.accounts(), ["Bearer a", "Bearer a", "Bearer b", "Bearer b"]);
    // The turn is the one the client sent.
    let turns = upstream.turns.lock().unwrap();
    assert_eq!(turns[2].1["input"], turns[1].1["input"]);
    assert_eq!(turns[2].1["type"], "response.create");
}

#[tokio::test]
async fn a_later_turn_refused_after_response_created_still_moves_and_hides_the_created_frame() {
    let upstream = Upstream::default();
    let mut refused = vec![json!({"type":"response.created","response":{"id":"resp_a"}})];
    refused.extend(limit());
    upstream.script("a", vec![hello("a"), refused]);
    let (_server, proxy, _dir) = proxy(&upstream, &["a", "b"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    turn(&mut ws, create("first")).await;
    let events = turn(&mut ws, create("second")).await;
    // Account a's created frame never reaches the client, and b's turn is the whole answer.
    assert_eq!(kinds(&events), ["response.created", "response.output_text.delta", "response.completed"]);
    assert_eq!(events[0]["response"]["id"], "resp_ws");
    assert_eq!(events[1]["delta"], "Bearer b");
    assert_eq!(upstream.accounts(), ["Bearer a", "Bearer a", "Bearer b"]);
}

#[tokio::test]
async fn a_later_turn_on_an_aged_out_connection_shows_only_the_replacement_connections_frames() {
    let upstream = Upstream::default();
    let aged = vec![
        json!({"type":"response.created","response":{"id":"resp_old"}}),
        json!({"type":"error","status":400,"error":{"type":"invalid_request_error",
            "code":"websocket_connection_limit_reached","message":"Create a new websocket connection to continue."}}),
    ];
    upstream.script("a", vec![hello("a"), aged]);
    let (_server, proxy, _dir) = proxy(&upstream, &["a"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    turn(&mut ws, create("first")).await;
    let events = turn(&mut ws, create("second")).await;
    // The old connection's created frame stays hidden, so the client sees one response ID.
    assert_eq!(kinds(&events), ["response.created", "response.output_text.delta", "response.completed"]);
    assert_eq!(events[0]["response"]["id"], "resp_ws");
    assert_eq!(upstream.accounts(), ["Bearer a", "Bearer a", "Bearer a"]);
}

#[tokio::test]
async fn held_frames_reach_the_client_in_order_when_the_turn_is_not_refused() {
    let upstream = Upstream::default();
    let slow = vec![
        json!({"type":"response.created","response":{"id":"resp_a"}}),
        json!({"type":"response.in_progress","response":{"id":"resp_a"}}),
        json!({"type":"response.output_text.delta","output_index":0,"delta":"late"}),
        json!({"type":"response.completed","response":{"id":"resp_a","status":"completed","output":[]}}),
    ];
    upstream.script("a", vec![hello("a"), slow]);
    let (_server, proxy, _dir) = proxy(&upstream, &["a", "b"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    turn(&mut ws, create("first")).await;
    let events = turn(&mut ws, create("second")).await;
    assert_eq!(
        kinds(&events),
        ["response.created", "response.in_progress", "response.output_text.delta", "response.completed"]
    );
    assert_eq!(events[0]["response"]["id"], "resp_a");
    assert_eq!(upstream.accounts(), ["Bearer a", "Bearer a"]);
}

#[tokio::test]
async fn one_later_turn_moves_within_a_single_attempt_budget() {
    let upstream = Upstream::default();
    upstream.script("a", vec![hello("a"), limit()]);
    upstream.script("b", vec![limit()]);
    let config = format!("{FILL_FIRST}max-attempts = 2\n");
    let (_server, proxy, _dir) = proxy(&upstream, &["a", "b", "c"], &config).await;
    let mut ws = connect(&proxy).await;
    turn(&mut ws, create("first")).await;
    let events = turn(&mut ws, create("second")).await;
    assert_eq!(kinds(&events), ["error"]);
    // Account a and account b used the turn's two attempts, so account c is never asked.
    assert_eq!(upstream.accounts(), ["Bearer a", "Bearer a", "Bearer b"]);
}

#[tokio::test]
async fn a_rejected_token_on_a_later_turn_moves_the_turn_without_refreshing_the_login() {
    let upstream = Upstream::default();
    let unauthorized =
        vec![json!({"type":"error","status":401,"error":{"code":"invalid_api_key","message":"Incorrect token"}})];
    upstream.script("a", vec![hello("a"), unauthorized]);
    let (_server, proxy, _dir) = proxy(&upstream, &["a", "b"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    turn(&mut ws, create("first")).await;
    let events = turn(&mut ws, create("second")).await;
    assert_eq!(events[1]["delta"], "Bearer b");
    assert_eq!(upstream.refreshes.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_later_turn_with_output_already_sent_is_never_moved() {
    let upstream = Upstream::default();
    let partial = vec![
        json!({"type":"response.created","response":{"id":"resp_ws"}}),
        json!({"type":"response.output_text.delta","output_index":0,"delta":"partial"}),
        limit().remove(0),
    ];
    upstream.script("a", vec![hello("a"), partial]);
    let (_server, proxy, _dir) = proxy(&upstream, &["a", "b"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    turn(&mut ws, create("first")).await;
    let events = turn(&mut ws, create("second")).await;
    assert_eq!(kinds(&events), ["response.created", "response.output_text.delta", "error"]);
    assert_eq!(upstream.accounts(), ["Bearer a", "Bearer a"]);
}

#[tokio::test]
async fn a_turn_that_continues_an_earlier_response_stays_on_its_connection() {
    // Another account is ready, so the client is asked to reconnect and send the conversation whole.
    let upstream = Upstream::default();
    upstream.script("a", vec![hello("a"), limit()]);
    let (_server, proxy, _dir) = proxy(&upstream, &["a", "b"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    turn(&mut ws, create("first")).await;
    send_event(&mut ws, continuation()).await;
    assert_eq!(close_code(&mut ws).await, 1012);
    assert_eq!(upstream.accounts(), ["Bearer a", "Bearer a"]);
}

#[tokio::test]
async fn a_continuation_refused_with_no_account_left_shows_the_refusal() {
    let upstream = Upstream::default();
    upstream.script("a", vec![hello("a"), limit()]);
    let (_server, proxy, _dir) = proxy(&upstream, &["a"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    turn(&mut ws, create("first")).await;
    let events = turn(&mut ws, continuation()).await;
    assert_eq!(events.last().unwrap()["type"], "error", "{events:?}");
    assert_eq!(events.last().unwrap()["status"], 429);
    assert_eq!(upstream.accounts(), ["Bearer a", "Bearer a"]);
}

#[tokio::test]
async fn when_no_account_takes_a_later_turn_the_client_gets_the_first_refusal() {
    let upstream = Upstream::default();
    upstream.script("a", vec![hello("a"), limit()]);
    upstream.script("b", vec![limit()]);
    let (_server, proxy, _dir) = proxy(&upstream, &["a", "b"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    turn(&mut ws, create("first")).await;
    let events = turn(&mut ws, create("second")).await;
    assert_eq!(kinds(&events), ["error"]);
    assert_eq!(events[0]["error"]["type"], "usage_limit_reached");
    assert_eq!(upstream.accounts(), ["Bearer a", "Bearer a", "Bearer b"]);
}

#[tokio::test]
async fn a_policy_block_is_a_request_fault_no_other_account_retries() {
    for code in [
        "bio_policy",
        "cyber_policy_violation",
        "misalignment_policy_violation",
        "content_policy_violation",
        "image_content_policy_violation",
    ] {
        let refuse = move || {
            reply(move |_, _| {
                sse(&[
                    json!({"type":"response.created","response":{"id":"resp-0","status":"in_progress"}}),
                    json!({"type":"response.failed","response":{"id":"resp-0","status":"failed",
                        "error":{"code":code,"message":"Blocked."}}}),
                ])
            })
        };
        let upstream = start(vec![("a", refuse()), ("b", refuse())]).await;
        let (gateway, _dir) = gateway(&upstream, &[("openai-oauth", "a"), ("openai-oauth", "b")], "");
        let body = json!({"model":"gpt-5.4","input":"question","stream":true});
        let (status, _, text) = call(&gateway, "/v1/responses", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{code}: {text}");
        assert_eq!(upstream.calls().len(), 1, "{code}");
    }
}

/// A gateway whose account lists `gpt-effort-probe`, and an upstream that answers requests to it.
async fn listed() -> (common::Server, std::sync::Arc<proxi::Gateway>, tempfile::TempDir) {
    let upstream = start_with(vec![("ready", common::chatgpt())], models()).await;
    let (gateway, dir) = gateway(&upstream, &[("openai-oauth", "ready")], "");
    assert!(gateway.refresh_models().await.is_empty());
    (upstream, gateway, dir)
}

#[tokio::test]
async fn native_efforts_are_fitted_to_the_levels_of_the_model() {
    let (upstream, gateway, _dir) = listed().await;
    let body = json!({"model":"gpt-effort-probe","reasoning":{"effort":"xhigh"},"input":[
        {"type":"configuration_update","reasoning":{"effort":"minimal"}},
        {"type":"configuration_update","reasoning":{"effort":"medium"}},
        {"type":"configuration_update","reasoning":{"effort":"none"}},
        {"role":"user","content":"hi"},
    ]});
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent: Value = upstream.received()[0].body.clone();
    assert_eq!(sent["reasoning"]["effort"], "high");
    let updates = sent["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "configuration_update")
        .map(|item| item["reasoning"]["effort"].clone())
        .collect::<Vec<_>>();
    // A model without `none` runs at its lowest level, and each update keeps its place.
    assert_eq!(updates, [json!("low"), json!("medium"), json!("low")]);
}

#[tokio::test]
async fn an_effort_of_an_unlisted_model_or_a_request_without_one_passes_unchanged() {
    let (upstream, gateway, _dir) = listed().await;
    let (status, _, text) = call(
        &gateway,
        "/v1/responses",
        json!({"model":"gpt-effort-unlisted","reasoning":{"effort":"xhigh","summary":"auto"},"input":"hi"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (status, _, text) = call(
        &gateway,
        "/v1/responses",
        json!({"model":"gpt-effort-probe","reasoning":{"summary":"auto"},"input":"hi"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let received = upstream.received();
    assert_eq!(received[0].body["reasoning"]["effort"], "xhigh");
    assert!(received[1].body["reasoning"].get("effort").is_none(), "{}", received[1].body["reasoning"]);
}

#[tokio::test]
async fn a_request_without_reasoning_gets_no_reasoning_key() {
    let (upstream, gateway, _dir) = listed().await;
    let body = json!({"model":"gpt-effort-probe","input":[
        {"type":"configuration_update","model":"gpt-effort-probe"},
        {"role":"user","content":"hi"},
    ]});
    let (status, _, text) = call(&gateway, "/v1/responses", body).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let sent = &upstream.received()[0].body;
    assert!(sent.get("reasoning").is_none(), "{sent}");
    assert!(sent["input"][0].get("reasoning").is_none(), "{sent}");
}

#[tokio::test]
async fn a_later_websocket_turn_gets_its_effort_fitted_too() {
    let upstream = Upstream::default();
    let (_server, proxy, _dir) = proxy(&upstream, &["a"], "").await;
    let mut ws = connect(&proxy).await;
    for effort in ["xhigh", "minimal"] {
        let event =
            json!({"type":"response.create","model":"gpt-effort-probe","input":"hi","reasoning":{"effort":effort}});
        send_event(&mut ws, event).await;
        while next_event(&mut ws).await["type"] != "response.completed" {}
    }
    let efforts =
        upstream.turns.lock().unwrap().iter().map(|(_, turn)| turn["reasoning"]["effort"].clone()).collect::<Vec<_>>();
    assert_eq!(efforts, [json!("high"), json!("low")]);
}

#[tokio::test]
async fn billing_quota_errors_fail_over_during_bootstrap_buffering() {
    let upstream = Upstream::default();
    upstream.script(
        "first",
        vec![vec![
            json!({"type":"response.created","response":{"id":"resp_a"}}),
            json!({"type":"response.failed","response":{"id":"resp_a","status":"failed",
                "error":{"code":"credit_balance_exhausted","message":"billing credit exhausted"}}}),
        ]],
    );
    upstream.script(
        "second",
        vec![vec![
            json!({"type":"response.created","response":{"id":"resp_b"}}),
            json!({"type":"error","error":{"type":"insufficient_quota","message":"quota exhausted"}}),
        ]],
    );
    let (_server, proxy, _dir) = proxy(&upstream, &["first", "second", "third"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    let events = turn(&mut ws, create("hello")).await;
    assert_eq!(
        events
            .iter()
            .find(|event| event["type"] == "response.output_text.delta")
            .and_then(|event| event["delta"].as_str()),
        Some("Bearer third")
    );
    assert_eq!(upstream.accounts(), ["Bearer first", "Bearer second", "Bearer third"]);
}

/// The code of the close frame that ends a socket, after any text frames still on it.
async fn close_code(ws: &mut wreq::ws::WebSocket) -> u16 {
    let message = tokio::time::timeout(std::time::Duration::from_secs(5), ws.recv()).await.unwrap();
    match message {
        Some(Ok(wreq::ws::message::Message::Close(Some(frame)))) => frame.code.into(),
        other => panic!("expected a close frame, got {other:?}"),
    }
}

/// ChatGPT's spent sharing allowance, named in the event itself rather than in a nested error.
fn shared_limit() -> Vec<Value> {
    vec![json!({"type":"error","code":"subscription_sharing_usage_limit_exceeded",
        "message":"You have reached your usage limit.","resets_in_seconds":7200})]
}

#[tokio::test]
async fn a_spent_shared_allowance_moves_the_turn_and_keeps_the_account_out_for_other_models() {
    let upstream = Upstream::default();
    upstream.script("a", vec![shared_limit()]);
    let (_server, proxy, _dir) = proxy(&upstream, &["a", "b"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    let events = turn(&mut ws, create("first")).await;
    assert_eq!(kinds(&events), ["response.created", "response.output_text.delta", "response.completed"]);
    assert_eq!(events[1]["delta"], "Bearer b");
    // The limit covers the account, so another model's turn goes straight to b.
    let mut other = connect(&proxy).await;
    let events = turn(&mut other, json!({"type":"response.create","model":"gpt-5.5","input":"other"})).await;
    assert_eq!(events[1]["delta"], "Bearer b");
    assert_eq!(upstream.accounts(), ["Bearer a", "Bearer b", "Bearer b"]);
}

/// An overloaded Codex backend, which names its own wait at the top of the frame and with the error.
fn overloaded(seconds: u64) -> Vec<Value> {
    let wait = json!({"retry-after":seconds.to_string(),"retry-after-ms":(seconds * 1000).to_string()});
    vec![json!({"type":"error","status":502,"headers":wait,"error":{"type":"service_unavailable_error",
        "code":"server_is_overloaded","message":"Our servers are currently overloaded.","headers":wait}})]
}

fn waits(frame: &Value) -> [Value; 3] {
    [
        frame["headers"]["retry-after"].clone(),
        frame["headers"]["retry-after-ms"].clone(),
        frame["error"]["headers"].clone(),
    ]
}

#[tokio::test]
async fn an_overload_with_a_ready_account_left_asks_for_no_wait_and_closes_for_backoff() {
    let upstream = Upstream::default();
    upstream.script("a", vec![overloaded(347)]);
    let config = format!("{FILL_FIRST}max-attempts = 1\n");
    let (_server, proxy, _dir) = proxy(&upstream, &["a", "b"], &config).await;
    let mut ws = connect(&proxy).await;
    let events = turn(&mut ws, create("first")).await;
    assert_eq!(kinds(&events), ["error"]);
    // Account b could take the next try at once, so neither the frame nor its error keeps a's wait.
    assert_eq!(waits(&events[0]), [Value::Null, Value::Null, Value::Null], "{}", events[0]);
    assert_eq!(close_code(&mut ws).await, 1013);
    assert_eq!(upstream.accounts(), ["Bearer a"]);
}

#[tokio::test]
async fn a_mixed_pool_explains_the_last_overload_frame() {
    let upstream = Upstream::default();
    upstream.script("a", vec![limit()]);
    upstream.script("b", vec![overloaded(30)]);
    let (_server, proxy, _dir) = proxy(&upstream, &["a", "b"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    let events = turn(&mut ws, create("first")).await;
    assert_eq!(kinds(&events), ["error"]);
    assert_eq!(
        events[0]["error"]["message"],
        "Our servers are currently overloaded. (blocked: temporary overload (1), quota cooldown (1))"
    );
    assert_eq!(close_code(&mut ws).await, 1013);
}

#[tokio::test]
async fn an_overload_on_every_account_waits_for_the_soonest_recovery() {
    let upstream = Upstream::default();
    upstream.script("a", vec![overloaded(30)]);
    upstream.script("b", vec![overloaded(600)]);
    let (_server, proxy, _dir) = proxy(&upstream, &["a", "b"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    let events = turn(&mut ws, create("first")).await;
    assert_eq!(kinds(&events), ["error"]);
    let [top, top_ms, nested] = waits(&events[0]);
    for wait in [&top, &nested["retry-after"]] {
        let seconds: u64 = wait.as_str().unwrap().parse().unwrap();
        assert!((29..=31).contains(&seconds), "{}", events[0]);
    }
    assert_eq!((top_ms, nested.get("retry-after-ms")), (Value::Null, None), "{}", events[0]);
    assert_eq!(close_code(&mut ws).await, 1013);
    assert_eq!(upstream.accounts(), ["Bearer a", "Bearer b"]);
}

/// A turn that continues `resp_ws` and fails with `error` after the client has seen output.
fn continued_failure(error: Vec<Value>) -> Vec<Value> {
    let mut events = vec![
        json!({"type":"response.created","response":{"id":"resp_next"}}),
        json!({"type":"response.output_text.delta","output_index":0,"delta":"partial"}),
    ];
    events.extend(error);
    events
}

fn continuation() -> Value {
    let mut next = create("second");
    next["previous_response_id"] = "resp_ws".into();
    next
}

#[tokio::test]
async fn a_continuation_that_fails_after_output_asks_the_client_to_reconnect_without_a_replay() {
    let upstream = Upstream::default();
    upstream.script("a", vec![hello("a"), continued_failure(overloaded(347))]);
    let (_server, proxy, _dir) = proxy(&upstream, &["a", "b"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    turn(&mut ws, create("first")).await;
    send_event(&mut ws, continuation()).await;
    // The output already sent stays, the error frame does not follow it, and the socket closes for a reconnect.
    assert_eq!(next_event(&mut ws).await["type"], "response.created");
    assert_eq!(next_event(&mut ws).await["delta"], "partial");
    assert_eq!(close_code(&mut ws).await, 1012);
    // No other account was sent the turn.
    assert_eq!(upstream.accounts(), ["Bearer a", "Bearer a"]);
}

#[tokio::test]
async fn a_continuation_overload_with_no_account_left_shows_the_error_then_closes_for_backoff() {
    let upstream = Upstream::default();
    upstream.script("a", vec![hello("a"), continued_failure(overloaded(347))]);
    let (_server, proxy, _dir) = proxy(&upstream, &["a"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    turn(&mut ws, create("first")).await;
    send_event(&mut ws, continuation()).await;
    let events = until_done(&mut ws).await;
    assert_eq!(kinds(&events), ["response.created", "response.output_text.delta", "error"]);
    assert_eq!(events[2]["error"]["code"], "server_is_overloaded");
    assert_eq!(close_code(&mut ws).await, 1013);
    assert_eq!(upstream.accounts(), ["Bearer a", "Bearer a"]);
}

#[tokio::test]
async fn websocket_audio_reaches_codex_as_a_data_url() {
    let upstream = Upstream::default();
    let (_server, proxy, _dir) = proxy(&upstream, &["a"], FILL_FIRST).await;
    let mut ws = connect(&proxy).await;
    let mut event = create("");
    event["input"] = json!([{"role":"user","content":[
        {"type":"input_audio","input_audio":{"data":"UklGRg==","format":"wav"}}
    ]}]);
    let events = turn(&mut ws, event).await;
    assert_eq!(events.last().unwrap()["type"], "response.completed");
    let turns = upstream.turns.lock().unwrap();
    assert_eq!(
        turns[0].1["input"][0]["content"][0],
        json!({"type":"input_audio","audio_url":"data:audio/wav;base64,UklGRg=="})
    );
}

#[tokio::test]
async fn duplex_quota_variants_cool_the_route_before_reconnect() {
    for failure in [
        json!({"type":"response.failed","response":{"error":{"code":"usage_limit_reached","resets_in_seconds":300}}}),
        json!({"type":"error","error_type":"usage_limit_reached","resets_in_seconds":300}),
        json!({"type":"response.failed","code":"model_cooldown"}),
        json!({"type":"response.failed","response":{"error":{"type":"model_cooldown"}}}),
    ] {
        let upstream = Upstream::default();
        upstream.script("a", vec![hello("a"), vec![failure.clone()]]);
        upstream.script("b", vec![hello("b")]);
        let (_server, proxy, _dir) = proxy(&upstream, &["a", "b"], FILL_FIRST).await;
        let mut ws = connect(&proxy).await;
        turn(&mut ws, create("first")).await;
        send_event(&mut ws, continuation()).await;
        assert_eq!(close_code(&mut ws).await, 1012, "{failure}");
        turn(&mut connect(&proxy).await, create("again")).await;
        assert_eq!(upstream.accounts(), ["Bearer a", "Bearer a", "Bearer b"], "{failure}");
    }
}
