mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use proxi::auth::{Credentials, Secret, Store};
use proxi::observability::{Caller, Database, Filter, GroupBy, LogStore, Outcome, Trace};
use proxi::pricing::{Price, Service, Tokens};
use proxi::providers::{OpenAiOAuth, Registry};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};
use tower::ServiceExt;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::prelude::*;

#[derive(Clone, Copy)]
enum Mode {
    Complete,
    Failed,
    Hanging,
    NoUsage,
    WebSocket,
}

async fn upstream(State(mode): State<Mode>, headers: HeaderMap) -> Response {
    if headers.get("authorization").is_some_and(|h| h == "Bearer limited") {
        return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "60")], Json(json!({"error":{"message":"limited"}})))
            .into_response();
    }
    let mut completed = json!({"type":"response.completed","response":{
        "id":"resp_test","model":"gpt-5.4","status":"completed",
        "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}],
        "usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":80},"output_tokens":10,"output_tokens_details":{"reasoning_tokens":6}}
    }});
    if matches!(mode, Mode::NoUsage) {
        completed["response"].as_object_mut().unwrap().remove("usage");
    }
    if matches!(mode, Mode::Failed) {
        completed = json!({"type":"response.failed","response":{"id":"resp_test","error":{"message":"broken"}}});
    }
    let start = [
        json!({"type":"response.created","response":{"id":"resp_test","model":"gpt-5.4"}}),
        json!({"type":"response.output_text.delta","output_index":0,"delta":"hello"}),
    ]
    .iter()
    .map(|v| format!("data: {v}\n\n"))
    .collect::<String>();
    if matches!(mode, Mode::Hanging) {
        let stream = futures_util::stream::once(async move { Ok::<_, std::convert::Infallible>(start) })
            .chain(futures_util::stream::pending());
        return ([("content-type", "text/event-stream")], Body::from_stream(stream)).into_response();
    }
    ([("content-type", "text/event-stream"), ("x-request-id", "upstream-123")], format!("{start}data: {completed}\n\n"))
        .into_response()
}

async fn upstream_ws(State(mode): State<Mode>, ws: axum::extract::WebSocketUpgrade) -> Response {
    if !matches!(mode, Mode::WebSocket) {
        return StatusCode::NOT_FOUND.into_response();
    }
    ws.on_upgrade(|mut socket| async move {
        while let Some(Ok(axum::extract::ws::Message::Text(_))) = socket.recv().await {
            for event in [
                json!({"type":"response.created","response":{"id":"ws_turn","model":"gpt-5.4"}}),
                json!({"type":"response.output_text.delta","output_index":0,"delta":"hello"}),
                json!({"type":"response.completed","response":{"id":"ws_turn","status":"completed","output":[],"usage":{"input_tokens":20,"output_tokens":4}}}),
            ] {
                if socket.send(axum::extract::ws::Message::Text(event.to_string().into())).await.is_err() { return; }
            }
        }
    })
}

struct Fixture {
    gateway: Arc<Gateway>,
    logs: LogStore,
    db: std::path::PathBuf,
    _dir: tempfile::TempDir,
    _upstream: common::Server,
}

impl Fixture {
    async fn new(mode: Mode, failover: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("logs.sqlite");
        let logs = LogStore::open(&db, &Default::default()).unwrap();
        logs.set_prices(proxi::pricing::catalog(
            &json!({"openai":{"models":{"gpt-5.4":{"cost":{"input":2.5,"output":15,"cache_read":0.25}}}}}),
            123,
        ));
        let app = Router::new().route("/responses", post(upstream).get(upstream_ws)).with_state(mode);
        let upstream = common::serve(app).await;
        let url = upstream.url.clone();
        let store = Store::new(dir.path().join("auth"));
        let mut registry = Registry::default();
        registry.register(Arc::new(OpenAiOAuth::with_endpoints(url.clone(), format!("{url}/token")))).unwrap();
        for (i, token) in if failover { vec!["limited", "ready"] } else { vec!["ready"] }.iter().enumerate() {
            store
                .insert(
                    "openai-oauth",
                    Credentials {
                        access_token: Secret::new(*token),
                        refresh_token: None,
                        expires_at: None,
                        account_id: None,
                        project_id: None,
                        email: None,
                        device_id: None,
                        client_id: None,
                        account_track: None,
                        refreshed_at: None,
                        issued: None,
                    },
                    Some(&format!("account-{i}")),
                )
                .unwrap();
        }
        let mut config = proxi::config::Config::default();
        config.routing.strategy = proxi::config::Strategy::FillFirst;
        config.keys.insert("laptop".into(), Secret::new("laptop-secret"));
        let gateway =
            Gateway::load(registry, store, Settings { logs: Some(logs.clone()), config, ..Default::default() })
                .unwrap();
        Self { gateway, logs, db, _dir: dir, _upstream: upstream }
    }

    async fn response(&self, ip: &str) -> Response {
        let mut request = Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("content-type", "application/json")
            .header("authorization", "Bearer laptop-secret")
            .header("user-agent", "codex/test")
            .header("x-forwarded-for", "203.0.113.99")
            .body(Body::from(json!({"model":"gpt-5.4","input":"private prompt","stream":true}).to_string()))
            .unwrap();
        request.extensions_mut().insert(ConnectInfo(ip.parse::<SocketAddr>().unwrap()));
        self.gateway.router().oneshot(request).await.unwrap()
    }
}

#[tokio::test]
async fn traces_link_ip_client_failover_usage_prices_and_server_logs() {
    let fixture = Fixture::new(Mode::Complete, true).await;
    let subscriber = tracing_subscriber::registry().with(fixture.logs.layer());
    let id = async {
        let response = fixture.response("100.90.0.7:1234").await;
        let id = response.headers()["x-proxi-request-id"].to_str().unwrap().to_string();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&bytes).contains("response.completed"));
        // Use a dedicated callsite so parallel tests without a subscriber cannot affect this logging check.
        let span = tracing::info_span!("audit_test",request_id=%id);
        tracing::info!(parent: &span,"request trace saved");
        id
    }
    .with_subscriber(subscriber)
    .await;
    fixture.logs.flush().await.unwrap();
    assert_eq!(fixture.logs.lost_records(), 0);
    let db = Database::open(&fixture.db).unwrap();
    let trace = db.trace(&id).unwrap();
    let record = &trace["request"];
    assert_eq!(record["caller"]["client_ip"], "100.90.0.7");
    assert_eq!(record["caller"]["peer_ip"], "100.90.0.7");
    assert_eq!(record["caller"]["client"], "laptop");
    assert_eq!(record["caller"]["user_agent"], "codex/test");
    assert_eq!(record["outcome"], "completed");
    assert!(record["first_output_ms"].is_number());
    let attempts = record["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["status"], 429);
    assert_eq!(attempts[0]["outcome"], "rejected");
    assert_eq!(attempts[0]["error"], "limited");
    assert!(attempts[1]["error"].is_null());
    assert_eq!(attempts[1]["outcome"], "completed");
    assert_eq!(attempts[1]["upstream_request_id"], "upstream-123");
    assert_eq!(attempts[1]["tokens"]["input"], 100);
    assert_eq!(attempts[1]["tokens"]["reasoning"], 6);
    assert!((attempts[1]["estimated_usd"].as_f64().unwrap() - 0.00022).abs() < 1e-12);
    assert_eq!(attempts[1]["price"]["fetched_at"], 123);
    let text = trace.to_string();
    assert!(!text.contains("laptop-secret"));
    assert!(!text.contains("private prompt"));
    assert!(!trace["logs"].as_array().unwrap().is_empty());
    for group in [GroupBy::Ip, GroupBy::Client, GroupBy::Model, GroupBy::Agent, GroupBy::Account] {
        let stats = db.stats(&Filter { limit: 100, ..Default::default() }, group).unwrap();
        assert_eq!(stats["groups"][0]["requests"], 1);
    }
    // The account that hit the rate limit gets a failure with no timings. The one that served the request gets the rest.
    let stats = db.stats(&Filter { limit: 100, ..Default::default() }, GroupBy::Account).unwrap();
    let groups = stats["groups"].as_array().unwrap();
    let group = |name: &str| groups.iter().find(|g| g["group"] == name).unwrap();
    assert_eq!((group("account-0")["failed"].as_u64(), group("account-0")["completed"].as_u64()), (Some(1), Some(0)));
    assert!(group("account-0")["p50_duration_ms"].is_null());
    assert_eq!((group("account-1")["failed"].as_u64(), group("account-1")["completed"].as_u64()), (Some(0), Some(1)));
    assert!(group("account-1")["p50_duration_ms"].is_number());
    let stats = db.stats(&Filter { limit: 100, ..Default::default() }, GroupBy::Agent).unwrap();
    let group = &stats["groups"][0];
    assert_eq!(group["group"], "codex/test");
    assert_eq!(group["completed"], 1);
    assert_eq!(group["cache_hit_rate"], 0.8);
    assert!(group["p50_first_output_ms"].is_number());
    fixture.logs.set_prices(proxi::pricing::catalog(
        &json!({"openai":{"models":{"gpt-5.4":{"cost":{"input":999,"output":999}}}}}),
        456,
    ));
    fixture.logs.flush().await.unwrap();
    assert_eq!(db.trace(&id).unwrap()["request"]["attempts"][1]["price"]["fetched_at"], 123);
}

#[tokio::test]
async fn streams_distinguish_upstream_failure_cancellation_and_missing_usage() {
    for (mode, expected) in
        [(Mode::Failed, "upstream_error"), (Mode::Hanging, "client_disconnected"), (Mode::NoUsage, "completed")]
    {
        let fixture = Fixture::new(mode, false).await;
        let response = fixture.response("192.168.1.9:4321").await;
        let id = response.headers()["x-proxi-request-id"].to_str().unwrap().to_string();
        if matches!(mode, Mode::Hanging) {
            let mut stream = response.into_body().into_data_stream();
            assert!(stream.next().await.is_some());
            drop(stream);
        } else {
            response.into_body().collect().await.unwrap();
        }
        fixture.logs.flush().await.unwrap();
        let trace = Database::open(&fixture.db).unwrap().trace(&id).unwrap();
        assert_eq!(trace["request"]["outcome"], expected);
        if matches!(mode, Mode::Failed) {
            assert_eq!(trace["request"]["attempts"][0]["error"], "broken");
        }
        if matches!(mode, Mode::NoUsage) {
            assert!(trace["request"]["attempts"][0]["tokens"]["input"].is_null());
            assert!(trace["request"]["attempts"][0]["estimated_usd"].is_null());
        }
    }
}

#[tokio::test]
async fn an_error_in_the_middle_of_a_stream_fails_the_attempt_even_when_a_normal_end_follows() {
    // Without its SSE name, a Claude error event does not end the stream, so the upstream can still stop normally.
    let error = json!({"type":"error","error":{"type":"api_error","message":"broken"}});
    let body = format!(
        "{}data: {error}\n\n{}",
        common::sse_body(&[
            json!({"type":"message_start","message":{"id":"msg-1","usage":{"input_tokens":1,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}),
        ]),
        common::sse_body(&[json!({"type":"message_stop"})]),
    );
    let upstream = common::start(vec![(
        "claude",
        common::reply(move |_, _| ([("content-type", "text/event-stream")], body.clone()).into_response()),
    )])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("logs.sqlite");
    let logs = LogStore::open(&db, &Default::default()).unwrap();
    let store = common::store(&dir);
    store.insert("anthropic-oauth", common::credentials("claude"), Some("claude")).unwrap();
    let gateway = Gateway::load(
        common::registry(&upstream.url),
        store,
        Settings { logs: Some(logs.clone()), ..Default::default() },
    )
    .unwrap();
    // A Responses client, so the gateway decodes every event of the translated stream.
    let request = common::request("/v1/responses")
        .body(Body::from(json!({"model":"claude-sonnet-4-6","input":"question","stream":true}).to_string()))
        .unwrap();
    let response = gateway.router().oneshot(request).await.unwrap();
    let id = response.headers()["x-proxi-request-id"].to_str().unwrap().to_string();
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body().collect().await.unwrap();
    logs.flush().await.unwrap();
    let trace = Database::open(&db).unwrap().trace(&id).unwrap();
    assert_eq!(trace["request"]["attempts"][0]["outcome"], "upstream_error");
    assert_eq!(trace["request"]["attempts"][0]["error"], "broken");
    assert_eq!(trace["request"]["outcome"], "upstream_error");
}

#[test]
fn forwarded_ip_requires_a_trusted_peer_and_walks_the_chain_from_the_right() {
    let peer = Some("10.0.0.2:7777".parse().unwrap());
    let mut headers = HeaderMap::new();
    headers.insert("x-forwarded-for", "203.0.113.1, 192.168.1.5, 10.0.0.3".parse().unwrap());
    let trusted = vec!["10.0.0.0/24".parse().unwrap()];
    assert_eq!(Caller::new(peer, &headers, &[]).client_ip.unwrap().to_string(), "10.0.0.2");
    assert_eq!(Caller::new(peer, &headers, &trusted).client_ip.unwrap().to_string(), "192.168.1.5");
    headers.insert("x-forwarded-for", "203.0.113.1, invalid".parse().unwrap());
    // An address the proxy forwards but nobody can read leaves the caller unknown.
    assert!(Caller::new(peer, &headers, &trusted).client_ip.is_none());
    assert!(Caller::new(None, &headers, &trusted).client_ip.is_none());
    headers.insert("tailscale-user-login", "someone@example.com".parse().unwrap());
    assert!(Caller::new(peer, &headers, &[]).tailscale_user.is_none());
    assert_eq!(Caller::new(peer, &headers, &trusted).tailscale_user.as_deref(), Some("someone@example.com"));
    headers.insert("x-forwarded-for", "2001:db8::12".parse().unwrap());
    assert_eq!(Caller::new(peer, &headers, &trusted).client_ip.unwrap().to_string(), "2001:db8::12");
    assert_eq!(
        Caller::new(Some("[::ffff:192.168.1.8]:9".parse().unwrap()), &headers, &[]).client_ip.unwrap().to_string(),
        "192.168.1.8"
    );
}

#[test]
fn costs_apply_context_tiers_and_do_not_double_charge_reasoning() {
    let price = Price {
        provider: "openai".into(),
        model: "test".into(),
        fetched_at: 0,
        cost: json!({
            "input":2,"output":10,"cache_read":0.2,"tiers":[{"tier":{"type":"context","size":272000},"input":4,"output":15,"cache_read":0.4}]
        }),
    };
    let usage = Tokens {
        input: Some(300000),
        output: Some(1000),
        cache_read: Some(200000),
        reasoning: Some(900),
        ..Default::default()
    };
    let standard = Service::default();
    assert!((price.estimate(&usage, &standard).unwrap() - 0.495).abs() < 1e-12);
    let priority = Service { service_tier: Some("priority".into()), ..Default::default() };
    assert!(price.estimate(&usage, &priority).is_none());
    assert!(price.estimate(&Tokens::default(), &standard).is_none());
    let mut claude = Tokens::default();
    claude.observe(
        proxi::ir::Upstream::Claude,
        &json!({"message":{"usage":{"input_tokens":10,"cache_read_input_tokens":90,"cache_creation_input_tokens":20}}}),
    );
    claude.observe(proxi::ir::Upstream::Claude, &json!({"usage":{"output_tokens":5}}));
    assert_eq!(claude.input, Some(120));
    assert_eq!(claude.output, Some(5));
}

#[test]
fn anthropic_usage_records_how_it_was_served_and_leaves_unknown_rates_unpriced() {
    let price = Price {
        provider: "anthropic".into(),
        model: "claude-opus-5-5".into(),
        fetched_at: 0,
        cost: json!({"input":5,"output":25,"cache_read":0.5,"cache_write":6.25}),
    };
    let event = |usage: Value| json!({"type":"message_delta","usage":usage});
    let mut tokens = Tokens::default();
    let mut service = Service::requested(&json!({"model":"claude-opus-5-5","speed":"fast"}));
    let start = json!({"type":"message_start","message":{"usage":{"input_tokens":100,"output_tokens":1,
        "service_tier":"standard","speed":"standard","inference_geo":"global"}}});
    tokens.observe(proxi::ir::Upstream::Claude, &start);
    service.observe(&start["message"], &start);
    let end = event(json!({"output_tokens":300,"output_tokens_details":{"thinking_tokens":120},
        "server_tool_use":{"web_search_requests":0}}));
    tokens.observe(proxi::ir::Upstream::Claude, &end);
    service.observe(&end, &end);
    assert_eq!((tokens.output, tokens.reasoning, tokens.web_search), (Some(300), Some(120), Some(0)));
    // The upstream's report replaces the requested speed; reasoning is part of the output, charged once.
    assert_eq!(service.speed.as_deref(), Some("standard"));
    assert!((price.estimate(&tokens, &service).unwrap() - 0.008).abs() < 1e-12);
    for (field, value) in [("speed", "fast"), ("inference_geo", "us"), ("service_tier", "priority")] {
        let mut served = service.clone();
        served.observe(&json!({}), &event(json!({ field: value })));
        assert!(price.estimate(&tokens, &served).is_none(), "{field}");
    }
    tokens.observe(proxi::ir::Upstream::Claude, &event(json!({"server_tool_use":{"web_search_requests":2}})));
    assert!(price.estimate(&tokens, &service).is_none());
}

#[tokio::test]
async fn websocket_turns_keep_client_ip_and_separate_usage_over_one_connection() {
    for mode in [Mode::WebSocket, Mode::Complete] {
        let fixture = Fixture::new(mode, false).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let gateway = fixture.gateway.clone();
        let proxy = tokio::spawn(async move {
            axum::serve(listener, gateway.router().into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
        });
        let response = proxi::gateway::http_client()
            .unwrap()
            .websocket(format!("ws://{addr}/v1/responses"))
            .header("authorization", "Bearer laptop-secret")
            .send()
            .await
            .unwrap();
        let mut ws = response.into_websocket().await.unwrap();
        for _ in 0..2 {
            ws.send(wreq::ws::message::Message::text(
                json!({"type":"response.create","model":"gpt-5.4","input":"question"}).to_string(),
            ))
            .await
            .unwrap();
            loop {
                let message =
                    tokio::time::timeout(std::time::Duration::from_secs(5), ws.next()).await.unwrap().unwrap().unwrap();
                if let wreq::ws::message::Message::Text(text) = message {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    if value["type"] == "response.completed" {
                        break;
                    }
                    assert_ne!(value["type"], "error", "{value}");
                }
            }
        }
        drop(ws);
        fixture.logs.flush().await.unwrap();
        let db = Database::open(&fixture.db).unwrap();
        let records = db.requests(&Filter { limit: 100, ..Default::default() }).unwrap();
        let turns = records.iter().filter(|r| r["transport"] == "websocket").collect::<Vec<_>>();
        assert_eq!(turns.len(), 2);
        for turn in &turns {
            assert_eq!(turn["caller"]["client_ip"], "127.0.0.1");
            assert_eq!(turn["caller"]["client"], "laptop");
            assert_eq!(turn["outcome"], "completed");
            assert!(turn["attempts"].as_array().unwrap().last().unwrap()["tokens"]["output"].is_number());
        }
        assert_eq!(
            db.stats(&Filter { limit: 10, ..Default::default() }, GroupBy::Client).unwrap()["groups"][0]["requests"],
            2
        );
        // Use the real HTTP server too: a known-length JSON body can end without another EOF poll.
        let response = proxi::gateway::http_client()
            .unwrap()
            .post(format!("http://{addr}/v1/responses"))
            .header("authorization", "Bearer laptop-secret")
            .header("x-forwarded-for", "203.0.113.99")
            .json(&json!({"model":"gpt-5.4","input":"buffered response","stream":false}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let id = response.headers()["x-proxi-request-id"].to_str().unwrap().to_string();
        response.bytes().await.unwrap();
        fixture.logs.flush().await.unwrap();
        let record = db.trace(&id).unwrap();
        assert_eq!(record["request"]["caller"]["client_ip"], "127.0.0.1");
        assert_eq!(record["request"]["outcome"], "completed");
        let parent = turns[0]["parent_id"].as_str().unwrap();
        assert_eq!(db.trace(parent).unwrap()["children"].as_array().unwrap().len(), 2);
        proxy.abort();
    }
}

#[tokio::test]
async fn account_reports_count_a_request_once_when_the_same_account_was_retried() {
    let fixture = Fixture::new(Mode::Complete, false).await;
    let trace = Trace::new(Some(fixture.logs.clone()), Caller::default(), "/v1/responses".into(), None);
    trace.request(&json!({"model":"gpt-5.4"}), proxi::providers::Operation::Generate, None);
    let account = fixture.gateway.accounts().pop().unwrap();
    let first = trace.attempt(&account, "gpt-5.4", &json!({}));
    first.finish(Outcome::Repair);
    let second = trace.attempt(&account, "gpt-5.4", &json!({}));
    second.value(proxi::ir::Upstream::Responses, &json!({"usage":{"input_tokens":20,"output_tokens":4}}));
    second.terminal(Outcome::Completed);
    trace.finish(Outcome::Completed);
    fixture.logs.flush().await.unwrap();
    let stats = Database::open(&fixture.db)
        .unwrap()
        .stats(&Filter { limit: 10, ..Default::default() }, GroupBy::Account)
        .unwrap();
    assert_eq!(stats["groups"][0]["requests"], 1);
    assert_eq!(stats["groups"][0]["completed"], 1);
    assert_eq!(stats["groups"][0]["input_tokens"], 20);
    assert_eq!(stats["groups"][0]["unpriced_attempts"], 1);
}

#[tokio::test]
async fn output_speed_counts_only_the_time_spent_writing() {
    let fixture = Fixture::new(Mode::Complete, false).await;
    let account = fixture.gateway.accounts().pop().unwrap();
    let trace = Trace::new(Some(fixture.logs.clone()), Caller::default(), "/v1/responses".into(), None);
    trace.request(&json!({"model":"gpt-5.4"}), proxi::providers::Operation::Generate, None);
    let attempt = trace.attempt(&account, "gpt-5.4", &json!({}));
    // The wait before the first output belongs to TTFT, not to the writing speed.
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    attempt.output();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    attempt.value(proxi::ir::Upstream::Responses, &json!({"usage":{"input_tokens":20,"output_tokens":100}}));
    attempt.terminal(Outcome::Completed);
    trace.finish(Outcome::Completed);
    fixture.logs.flush().await.unwrap();
    let stats = Database::open(&fixture.db)
        .unwrap()
        .stats(&Filter { limit: 10, ..Default::default() }, GroupBy::Model)
        .unwrap();
    // 100 tokens over at least 200 ms of writing is at most 500 per second. Counting the wait would give under 84.
    let rate = stats["groups"][0]["output_tokens_per_second"].as_f64().unwrap();
    assert!((100.0..=500.0).contains(&rate), "{rate}");
}

#[tokio::test]
async fn database_failure_does_not_stop_inference_and_is_reported() {
    let fixture = Fixture::new(Mode::Complete, false).await;
    let db = rusqlite::Connection::open(&fixture.db).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_trace BEFORE INSERT ON requests BEGIN SELECT RAISE(FAIL,'test log write failure'); END;",
    )
    .unwrap();
    let response = fixture.response("192.168.1.9:1234").await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&bytes).contains("response.completed"));
    fixture.logs.flush().await.unwrap();
    assert!(fixture.logs.lost_records() > 0);
}

#[tokio::test]
async fn storage_limits_finished_history_recovers_interrupted_requests_and_cli_reads_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("logs.sqlite");
    let config = proxi::config::Observability { max_requests: 1, ..Default::default() };
    let logs = LogStore::open(&path, &config).unwrap();
    assert!(LogStore::open(&path, &config).is_err());
    for _ in 0..2 {
        let trace = Trace::new(Some(logs.clone()), Caller::default(), "/v1/responses".into(), None);
        trace.finish(Outcome::Completed);
    }
    let interrupted = Trace::new(Some(logs.clone()), Caller::default(), "/v1/responses".into(), None);
    interrupted.request(&json!({"model":"gpt-5.4"}), proxi::providers::Operation::Generate, None);
    let id = interrupted.id();
    logs.flush().await.unwrap();
    assert_eq!(Database::open(&path).unwrap().requests(&Filter { limit: 100, ..Default::default() }).unwrap().len(), 2);
    drop(interrupted);
    drop(logs);
    let recovered = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            match LogStore::open(&path, &config) {
                Ok(logs) => break logs,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .unwrap();
    recovered.flush().await.unwrap();
    let db = Database::open(&path).unwrap();
    assert_eq!(db.trace(&id).unwrap()["request"]["outcome"], "interrupted");
    assert_eq!(db.requests(&Filter { limit: 100, ..Default::default() }).unwrap().len(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_proxi"))
        .env("PROXI_HOME", dir.path())
        .args(["requests", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(serde_json::from_slice::<Value>(&output.stdout).unwrap().as_array().unwrap().len(), 1);
    let cli = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_proxi"))
            .env("PROXI_HOME", dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    };
    let table = cli(&["requests"]);
    assert!(table.contains(&id) && table.contains("interrupted"), "{table}");
    assert_eq!(serde_json::from_str::<Value>(&cli(&["requests", &id])).unwrap()["request"]["id"], id.as_str());
    let table = cli(&["stats", "--group-by", "model"]);
    let lines = table.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 2, "{table}");
    assert!(
        lines[0].starts_with("MODEL") && lines[0].contains("CACHE HIT") && lines[0].contains("COST USD"),
        "{table}"
    );
    assert_eq!(
        lines[1].split_whitespace().collect::<Vec<_>>(),
        ["gpt-5.4", "1", "0", "0", "-", "-", "-", "-", "-", "-", "-"]
    );
    let stats = serde_json::from_str::<Value>(&cli(&["stats", "--group-by", "model", "--json"])).unwrap();
    assert_eq!(stats["groups"].as_array().unwrap().len(), 1);
    assert_eq!(stats["groups"][0]["group"], "gpt-5.4");
    assert_eq!(stats["groups"][0]["requests"], 1);
    assert_eq!(stats["groups"][0]["incomplete"], 1);
    assert_eq!(stats["groups"][0]["failed"], 0);
    assert!(stats["groups"][0]["input_tokens"].is_null());
    let filtered = serde_json::from_str::<Value>(&cli(&["stats", "--model", "missing", "--json"])).unwrap();
    assert!(filtered["groups"].as_array().unwrap().is_empty());
    assert!(!dir.path().join("config.toml").exists());
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_proxi"))
        .env("PROXI_HOME", dir.path())
        .args(["requests", "--since", "1秒"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
}

#[tokio::test]
async fn retention_removes_old_in_progress_requests_but_keeps_recent_ones() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("logs.sqlite");
    let logs = LogStore::open(&path, &Default::default()).unwrap();
    // A request whose final write was dropped stays in progress, so no restart has marked it yet.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "INSERT INTO requests(id,started_at,path,transport,client,outcome,detail) VALUES('old',1,'/','http','c','in_progress','{}')",
            [],
        )
        .unwrap();
    let recent = Trace::new(Some(logs.clone()), Caller::default(), "/v1/responses".into(), None);
    recent.request(&json!({"model":"gpt-5.4"}), proxi::providers::Operation::Generate, None);
    logs.flush().await.unwrap();
    let db = Database::open(&path).unwrap();
    assert!(db.trace("old").is_err());
    assert!(db.trace(&recent.id()).is_ok());
}

#[tokio::test]
async fn prompt_prefix_changes_are_located_within_a_session() {
    let fixture = Fixture::new(Mode::Complete, false).await;
    let account = fixture.gateway.accounts().pop().unwrap();
    let mut ids = vec![];
    for input in [json!([{"a":1},{"b":2}]), json!([{"a":1},{"b":2},{"c":3}]), json!([{"a":1},{"x":9},{"c":3}])] {
        let trace = Trace::new(Some(fixture.logs.clone()), Caller::default(), "/v1/responses".into(), None);
        trace.request(&json!({"model":"gpt-5.4"}), proxi::providers::Operation::Generate, Some("session".into()));
        trace.attempt(&account, "gpt-5.4", &json!({"tools":[], "input":input})).terminal(Outcome::Completed);
        trace.finish(Outcome::Completed);
        ids.push(trace.id());
    }
    fixture.logs.flush().await.unwrap();
    let db = Database::open(&fixture.db).unwrap();
    let prefix = |id: &str| db.trace(id).unwrap()["request"]["attempts"][0]["prefix"].clone();
    assert!(prefix(&ids[0]).is_null());
    assert_eq!(prefix(&ids[1]), json!({"segments":4,"previous":3,"reused":3,"changed":null}));
    assert_eq!(prefix(&ids[2]), json!({"segments":4,"previous":4,"reused":2,"changed":"input[1]"}));
    let text = db.trace(&ids[2]).unwrap().to_string();
    assert!(!text.contains("\"x\""), "prompt items are hashed, not stored");
}

#[tokio::test]
async fn open_without_prune_preserves_older_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("logs.sqlite");
    {
        let logs =
            LogStore::open(&path, &proxi::config::Observability { retention_days: 365, ..Default::default() }).unwrap();
        logs.flush().await.unwrap();
    }
    // Insert a row older than the default 30-day retention window.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "INSERT INTO requests(id,started_at,path,transport,client,outcome,detail) VALUES('old-row',1,'/','http','c','completed','{}')",
            [],
        )
        .unwrap();
    let logs = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            match LogStore::open_without_prune(&path) {
                Ok(logs) => break logs,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .unwrap();
    logs.flush().await.unwrap();
    drop(logs);
    let db = Database::open(&path).unwrap();
    assert!(db.trace("old-row").is_ok());
}
