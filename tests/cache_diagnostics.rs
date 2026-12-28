mod common;

use axum::body::Body;
use http_body_util::BodyExt;
use proxi::observability::{Caller, Database, Filter, GroupBy, LogStore, Outcome, RequestFilter, Trace};
use proxi::providers::Operation;
use proxi::{Gateway, Settings};
use serde_json::json;
use tower::ServiceExt;

#[tokio::test]
async fn request_reports_cache_writes_session_and_prefix_continuity_without_adding_hourly_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("logs.sqlite");
    let logs = LogStore::open(&path, &Default::default()).unwrap();
    let trace = Trace::new(
        Some(logs.clone()),
        Caller { client: "test".into(), ..Default::default() },
        "/v1/responses".into(),
        None,
    );
    trace.request(&json!({"model":"test-model"}), Operation::Generate, Some("hash-session-42".into()));
    trace.event("affinity", json!({"account":"acct","previous_account":"other","reason":"failover"}));
    trace.finish(Outcome::Completed);
    logs.flush().await.unwrap();

    let id = trace.id();
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection.execute(
        "INSERT INTO attempts(request_id,number,account,billing,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,estimated_usd,detail)
         VALUES(?1,1,'acct','subscription',100,4,20,7,NULL,?2)",
        rusqlite::params![id, json!({"provider":"test","model":"test-model","outcome":"completed","status":200,
            "duration_ms":12,"tokens":{"cache_write":7,"cache_write_1h":3},
            "prefix":{"segments":5,"previous":4,"reused":3,"changed":"tools"}}).to_string()],
    ).unwrap();
    drop(connection);

    let db = Database::open(&path).unwrap();
    let page = db.request_page(&RequestFilter { limit: 1, ..Default::default() }).unwrap();
    let request = &page.requests[0];
    assert_eq!(request.session_id.as_deref(), Some("hash-session-42"));
    assert_eq!(request.affinity.as_ref().unwrap()["reason"], "failover");
    assert_eq!(request.cache_write_tokens, Some(7));
    assert_eq!(request.attempts[0].cache_write_tokens, Some(7));
    assert_eq!(request.attempts[0].prefix_reused, Some(3));
    assert_eq!(request.attempts[0].prefix_changed.as_deref(), Some("tools"));

    let stats = db.stats(&Filter { limit: 20, ..Default::default() }, GroupBy::Model).unwrap();
    assert_eq!(stats["groups"][0]["cache_write_tokens"], 7);
    assert_eq!(stats["groups"][0]["cache_hit_rate"], 0.2);
}

#[tokio::test]
async fn unknown_cache_write_counts_stay_null() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("logs.sqlite");
    let logs = LogStore::open(&path, &Default::default()).unwrap();
    let trace = Trace::new(
        Some(logs.clone()),
        Caller { client: "test".into(), ..Default::default() },
        "/v1/responses".into(),
        None,
    );
    trace.request(&json!({"model":"test-model"}), Operation::Generate, None);
    trace.finish(Outcome::Completed);
    logs.flush().await.unwrap();

    let known = Trace::new(
        Some(logs.clone()),
        Caller { client: "test".into(), ..Default::default() },
        "/v1/responses".into(),
        None,
    );
    known.request(&json!({"model":"test-model"}), Operation::Generate, None);
    known.finish(Outcome::Completed);
    logs.flush().await.unwrap();
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection.execute(
        "INSERT INTO attempts(request_id,number,account,billing,input_tokens,output_tokens,cache_read_tokens,estimated_usd,detail)
         VALUES(?1,1,'acct','subscription',100,4,50,NULL,?2)",
        rusqlite::params![known.id(), json!({"provider":"test","model":"test-model","outcome":"completed",
            "tokens":{}}).to_string()],
    ).unwrap();
    connection.execute(
        "INSERT INTO attempts(request_id,number,account,billing,input_tokens,output_tokens,cache_read_tokens,estimated_usd,detail)
         VALUES(?1,1,'acct','subscription',100,4,NULL,NULL,?2)",
        rusqlite::params![trace.id(), json!({"provider":"test","model":"test-model","outcome":"completed",
            "tokens":{}}).to_string()],
    ).unwrap();
    drop(connection);

    let db = Database::open(&path).unwrap();
    assert_eq!(
        db.request_page(&RequestFilter { limit: 1, ..Default::default() }).unwrap().requests[0].cache_write_tokens,
        None
    );
    let stats = db.stats(&Filter { limit: 20, ..Default::default() }, GroupBy::Model).unwrap();
    assert!(stats["groups"][0]["cache_write_tokens"].is_null());
    assert_eq!(stats["groups"][0]["cache_hit_rate"], 0.5);
}

#[tokio::test]
async fn mock_claude_cache_usage_reaches_request_report_and_aggregate_stats() {
    let upstream = common::start(vec![(
        "claude",
        common::reply(|_, _| {
            common::sse(&[
                json!({"type":"message_start","message":{"id":"msg-cache","model":"claude-sonnet-4-6",
                    "usage":{"input_tokens":80,"cache_read_input_tokens":60,"cache_creation_input_tokens":20,
                        "cache_creation":{"ephemeral_1h_input_tokens":5},"output_tokens":0}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
                json!({"type":"message_stop"}),
            ])
        }),
    )])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("logs.sqlite");
    let logs = LogStore::open(&path, &Default::default()).unwrap();
    let store = common::store(&dir);
    store.insert("anthropic-oauth", common::credentials("claude"), Some("claude")).unwrap();
    let gateway = Gateway::load(
        common::registry(&upstream.url),
        store,
        Settings { logs: Some(logs.clone()), ..Default::default() },
    )
    .unwrap();
    let request = common::request("/v1/messages")
        .body(Body::from(json!({"model":"claude-sonnet-4-6","max_tokens":32,"messages":[{"role":"user","content":"hello"}],"stream":true}).to_string()))
        .unwrap();
    let response = gateway.router().oneshot(request).await.unwrap();
    let id = response.headers()["x-proxi-request-id"].to_str().unwrap().to_string();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    response.into_body().collect().await.unwrap();
    logs.flush().await.unwrap();

    let db = Database::open(&path).unwrap();
    let attempt = &db.trace(&id).unwrap()["request"]["attempts"][0];
    assert_eq!(attempt["tokens"]["cache_read"], 60);
    assert_eq!(attempt["tokens"]["cache_write"], 20);
    assert_eq!(attempt["tokens"]["cache_write_1h"], 5);
    let stats = db.stats(&Filter { limit: 10, ..Default::default() }, GroupBy::Model).unwrap();
    assert_eq!(stats["groups"][0]["cache_read_tokens"], 60);
    assert_eq!(stats["groups"][0]["cache_write_tokens"], 20);
    assert_eq!(stats["groups"][0]["cache_hit_rate"], 0.375);
}
