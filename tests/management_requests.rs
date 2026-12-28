mod common;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use proxi::auth::Store;
use proxi::config::Config;
use proxi::observability::{Caller, LogStore, Outcome, Trace};
use proxi::providers::{OpenAiOAuth, Operation, Registry};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};
use tower::ServiceExt;

struct Fixture {
    gateway: Arc<Gateway>,
    logs: Option<LogStore>,
    cookie: Mutex<Option<String>>,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new(logs: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        Config::create_default(&config_path).unwrap();
        let mut config = Config::load(&config_path).unwrap();
        config.dashboard.password = Some(proxi::auth::Secret::new("test-dashboard-password"));
        config.observability.capture_content = true;
        let logs = logs.then(|| LogStore::open(&dir.path().join("logs.sqlite"), &config.observability).unwrap());
        let gateway = Gateway::load(
            Registry::builtins(),
            Store::new(dir.path().join("auth")),
            Settings { config, config_path: Some(config_path), logs: logs.clone(), ..Settings::default() },
        )
        .unwrap();
        Self { gateway, logs, cookie: Mutex::new(None), _dir: dir }
    }

    async fn request(&self, method: Method, path: &str, token: Option<&str>, body: Value) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost:7769")
            .header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("x-proxi-admin", token);
        }
        if let Some(cookie) = self.cookie.lock().unwrap().clone() {
            request = request.header("cookie", cookie);
        }
        let body = if path == "/admin/session" { json!({"password":"test-dashboard-password"}) } else { body };
        let mut request = request.body(Body::from(body.to_string())).unwrap();
        request.extensions_mut().insert(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()));
        let response = self.gateway.router().oneshot(request).await.unwrap();
        let status = response.status();
        if let Some(cookie) = response.headers().get("set-cookie").and_then(|value| value.to_str().ok()) {
            *self.cookie.lock().unwrap() = Some(cookie.split(';').next().unwrap().to_owned());
        }
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn token(&self) -> String {
        let (status, _) = self.request(Method::POST, "/admin/session", None, json!({})).await;
        assert_eq!(status, StatusCode::OK);
        let (_, boot) = self.request(Method::GET, "/admin/bootstrap", None, json!({})).await;
        boot["token"].as_str().unwrap().to_owned()
    }

    async fn add_request(&self, client: &str, path: &str, content: &str) -> String {
        let trace =
            Trace::new(self.logs.clone(), Caller { client: client.into(), ..Caller::default() }, path.into(), None);
        trace.request(
            &json!({"model":"summary-model", "stream":true, "input":[{"text":content}]}),
            Operation::Generate,
            None,
        );
        let id = trace.id();
        if content == "finish-me" {
            trace.finish(Outcome::Completed);
        }
        self.logs.as_ref().unwrap().flush().await.unwrap();
        id
    }
}

#[tokio::test]
async fn request_pages_use_keyset_cursors_and_literal_immutable_search() {
    let fixture = Fixture::new(true);
    let token = fixture.token().await;
    let older = fixture.add_request("cli", "/v1/older", "private prompt alpha").await;
    let literal = fixture.add_request("client_%", "/v1/100%_literal", "private prompt beta").await;
    let newest = fixture.add_request("cli", "/v1/newest", "private prompt gamma").await;
    rusqlite::Connection::open(fixture.logs.as_ref().unwrap().path())
        .unwrap()
        .execute("UPDATE requests SET started_at=123456789", [])
        .unwrap();
    let mut expected = [older.clone(), literal.clone(), newest.clone()];
    expected.sort_by(|left, right| right.cmp(left));

    let (status, tail) = fixture.request(Method::GET, "/admin/requests?limit=2", Some(&token), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{tail}");
    assert_eq!(tail["available"], true);
    assert_eq!(tail["requests"].as_array().unwrap().len(), 2);
    let page_ids =
        tail["requests"].as_array().unwrap().iter().map(|request| request["id"].as_str().unwrap()).collect::<Vec<_>>();
    assert_eq!(page_ids, expected[..2]);
    assert_eq!(tail["has_older"], true);
    assert_eq!(tail["has_more"], false);
    assert!(!tail.to_string().contains("private prompt"), "captured prompt must not leave the store");
    let older_cursor = tail["requests"][1]["cursor"].as_str().unwrap();
    let (status, page) = fixture
        .request(Method::GET, &format!("/admin/requests?limit=2&before={older_cursor}"), Some(&token), json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["requests"].as_array().unwrap().len(), 1);
    assert_eq!(page["requests"][0]["id"], expected[2]);
    assert_eq!(page["has_older"], false);
    let after_cursor = page["requests"][0]["cursor"].as_str().unwrap();
    let (status, newer) = fixture
        .request(Method::GET, &format!("/admin/requests?limit=1&after={after_cursor}"), Some(&token), json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{newer}");
    assert_eq!(newer["requests"].as_array().unwrap().len(), 1);
    assert_eq!(newer["has_more"], true);
    assert_eq!(newer["has_older"], false);

    let (status, searched) = fixture.request(Method::GET, "/admin/requests?search=%25_", Some(&token), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{searched}");
    assert_eq!(searched["requests"].as_array().unwrap().len(), 1);
    assert_eq!(searched["requests"][0]["id"], literal);
    let (status, immutable_only) =
        fixture.request(Method::GET, "/admin/requests?search=completed", Some(&token), json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(immutable_only["requests"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn requests_can_be_limited_to_failures() {
    let fixture = Fixture::new(true);
    let token = fixture.token().await;
    fixture.add_request("cli", "/v1/completed", "finish-me").await;
    fixture.add_request("cli", "/v1/running", "still going").await;
    let mut failed = Vec::new();
    for outcome in ["upstream_error", "refused", "client_disconnected"] {
        let id = fixture.add_request("cli", "/v1/ended", outcome).await;
        rusqlite::Connection::open(fixture.logs.as_ref().unwrap().path())
            .unwrap()
            .execute("UPDATE requests SET outcome=?1 WHERE id=?2", [outcome, &id])
            .unwrap();
        // Someone who hangs up did not see a failure.
        if outcome != "client_disconnected" {
            failed.push(id);
        }
    }
    let (status, page) = fixture.request(Method::GET, "/admin/requests?status=failed", Some(&token), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let mut ids = page["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|request| request["id"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    ids.sort();
    failed.sort();
    assert_eq!(ids, failed);
}

#[tokio::test]
async fn completed_mock_upstream_request_maps_the_compact_summary_fields() {
    let response_events = vec![
        json!({"type":"response.created","response":{"id":"response-summary","model":"gpt-5.4"}}),
        json!({"type":"response.output_text.delta","output_index":0,"delta":"hello"}),
        json!({"type":"response.completed","response":{"id":"response-summary","object":"response","status":"completed",
            "model":"gpt-5.4","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}],
            "usage":{"input_tokens":10,"output_tokens":3,"input_tokens_details":{"cached_tokens":2}}}}),
    ];
    let upstream = common::start(vec![("ready", common::reply(move |_, _| common::sse(&response_events)))]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config {
        dashboard: proxi::config::Dashboard { password: Some(proxi::auth::Secret::new("test-dashboard-password")) },
        ..Default::default()
    };
    config.observability.capture_content = true;
    config.keys.insert("laptop".into(), proxi::auth::Secret::new("laptop-secret"));
    let logs = LogStore::open(&dir.path().join("logs.sqlite"), &config.observability).unwrap();
    logs.set_prices(proxi::pricing::catalog(
        &json!({"openai":{"models":{"gpt-5.4":{"cost":{"input":2.5,"output":15,"cache_read":0.25}}}}}),
        123,
    ));
    let store = Store::new(dir.path().join("auth"));
    store.insert("openai-oauth", common::credentials("ready"), Some("summary-account")).unwrap();
    let mut registry = Registry::default();
    registry
        .register(Arc::new(OpenAiOAuth::with_endpoints(upstream.url.clone(), format!("{}/token", upstream.url))))
        .unwrap();
    let gateway =
        Gateway::load(registry, store, Settings { config, logs: Some(logs.clone()), ..Settings::default() }).unwrap();
    let fixture = Fixture { gateway, logs: Some(logs.clone()), cookie: Mutex::new(None), _dir: dir };

    let mut inference = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header("content-type", "application/json")
        .header("authorization", "Bearer laptop-secret")
        .header("user-agent", "codex-cli/test")
        .body(Body::from(json!({"model":"gpt-5.4","input":"private content","stream":true}).to_string()))
        .unwrap();
    inference.extensions_mut().insert(ConnectInfo("127.0.0.1:4321".parse::<SocketAddr>().unwrap()));
    let response = fixture.gateway.router().oneshot(inference).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let id = response.headers()["x-proxi-request-id"].to_str().unwrap().to_owned();
    let token = fixture.token().await;
    logs.flush().await.unwrap();
    let (status, running) =
        fixture.request(Method::GET, &format!("/admin/requests/{id}"), Some(&token), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{running}");
    assert_eq!(running["request"]["outcome"], "in_progress");
    assert_eq!(running["request"]["attempts"][0]["account"], "summary-account");
    assert_eq!(running["request"]["attempts"][0]["status"], 200);
    response.into_body().collect().await.unwrap();
    logs.flush().await.unwrap();

    let (status, page) = fixture.request(Method::GET, "/admin/requests", Some(&token), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let summary = page["requests"].as_array().unwrap().iter().find(|summary| summary["id"] == id).unwrap();
    assert_eq!(summary["client"], "laptop");
    assert_eq!(summary["client_ip"], "127.0.0.1");
    assert_eq!(summary["device"], "this machine");
    assert_eq!(summary["user_agent"], "codex-cli/test");
    assert_eq!(summary["model"], "gpt-5.4");
    assert_eq!(summary["path"], "/v1/responses");
    assert_eq!(summary["transport"], "http");
    assert_eq!(summary["operation"], "Generate");
    assert_eq!(summary["status"], 200);
    assert_eq!(summary["outcome"], "completed");
    assert!(summary["duration_ms"].as_u64().is_some());
    assert!(summary["first_output_ms"].as_u64().is_some());
    assert_eq!(summary["input_tokens"], 10);
    assert_eq!(summary["output_tokens"], 3);
    assert_eq!(summary["cache_read_tokens"], 2);
    assert!(summary["estimated_usd"].as_f64().unwrap() > 0.0);
    assert_eq!(summary["attempts"][0]["number"], 1);
    assert_eq!(summary["attempts"][0]["provider"], "openai-oauth");
    assert_eq!(summary["attempts"][0]["account"], "summary-account");
    assert_eq!(summary["attempts"][0]["model"], "gpt-5.4");
    assert_eq!(summary["attempts"][0]["outcome"], "completed");
    assert_eq!(summary["attempts"][0]["status"], 200);
    assert!(summary["attempts"][0]["duration_ms"].as_u64().is_some());
    assert!(!summary.to_string().contains("private content"));
    let (status, detail) =
        fixture.request(Method::GET, &format!("/admin/requests/{id}"), Some(&token), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["request"]["id"], id);
    assert_eq!(detail["request"]["device"], "this machine");
    assert!(detail["request"]["attempts"][0]["started_at"].as_i64().is_some());
    assert!(detail["request"]["attempts"][0]["first_output_ms"].as_i64().is_some());
    let routing = detail["events"].as_array().unwrap().iter().find(|event| event["kind"] == "routing").unwrap();
    assert_eq!(routing["data"]["candidates"], json!(["summary-account"]));
    assert_eq!(routing["data"]["ranking"][0]["account"], "summary-account");
    assert!(routing["data"]["ranking"][0]["score"].as_f64().is_some());
    assert!(!detail.to_string().contains("private content"));
    assert!(!detail.to_string().contains("laptop-secret"));
    assert!(detail["request"].get("input").is_none());
    assert!(detail["request"]["attempts"][0].get("response").is_none());
}

#[tokio::test]
async fn request_details_update_live_and_bound_linked_diagnostics() {
    let fixture = Fixture::new(true);
    let token = fixture.token().await;
    let trace = Trace::new(fixture.logs.clone(), Caller::default(), "/v1/responses".into(), None);
    trace.request(&json!({"model":"test-model","input":"private prompt"}), Operation::Generate, None);
    let path = format!("/admin/requests/{}", trace.id());
    trace.event("retry", json!({"account":"test-account","reason":"server_error"}));
    fixture.logs.as_ref().unwrap().flush().await.unwrap();
    let (status, detail) = fixture.request(Method::GET, &path, Some(&token), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["request"]["outcome"], "in_progress");
    assert_eq!(detail["events"][0]["kind"], "retry");
    assert_eq!(detail["events"][0]["data"]["reason"], "server_error");
    assert!(detail["events"][0]["elapsed_ms"].as_u64().is_some());
    assert!(!detail.to_string().contains("private prompt"));

    let db = rusqlite::Connection::open(fixture.logs.as_ref().unwrap().path()).unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    for index in 0..502 {
        db.execute(
            "INSERT INTO logs(at,level,target,request_id,fields) VALUES(?1,'INFO','proxi::gateway',?2,?3)",
            rusqlite::params![now + index, trace.id(), json!({"message":format!("linked {index}")}).to_string()],
        )
        .unwrap();
    }
    db.execute(
        "INSERT INTO logs(at,level,target,request_id,fields) VALUES(?1,'WARN','proxi',NULL,?2)",
        rusqlite::params![now, json!({"message":"unrelated server message"}).to_string()],
    )
    .unwrap();
    drop(db);
    trace.finish(Outcome::Completed);
    fixture.logs.as_ref().unwrap().flush().await.unwrap();
    let (status, detail) = fixture.request(Method::GET, &path, Some(&token), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["request"]["outcome"], "completed");
    assert_eq!(detail["logs"].as_array().unwrap().len(), 500);
    assert_eq!(detail["logs_truncated"], true);
    assert_eq!(detail["logs"][0]["fields"]["message"], "linked 0");
    assert_eq!(detail["logs"][499]["fields"]["message"], "linked 499");
    assert!(!detail.to_string().contains("unrelated server message"));
}

#[tokio::test]
async fn request_updates_find_loaded_rows_by_id_and_exclude_captured_content() {
    let fixture = Fixture::new(true);
    let token = fixture.token().await;
    let trace = Trace::new(
        fixture.logs.clone(),
        Caller { client: "cli".into(), ..Caller::default() },
        "/v1/running".into(),
        None,
    );
    trace.request(&json!({"model":"summary-model", "input":[{"text":"secret body value"}]}), Operation::Generate, None);
    let id = trace.id();
    fixture.logs.as_ref().unwrap().flush().await.unwrap();
    let (status, running) =
        fixture.request(Method::POST, "/admin/requests/updates", Some(&token), json!({"ids":[id]})).await;
    assert_eq!(status, StatusCode::OK, "{running}");
    assert_eq!(running["requests"][0]["outcome"], "in_progress");
    assert!(!running.to_string().contains("secret body value"));
    trace.finish(Outcome::Completed);
    fixture.logs.as_ref().unwrap().flush().await.unwrap();
    let (status, completed) =
        fixture.request(Method::POST, "/admin/requests/updates", Some(&token), json!({"ids":[id]})).await;
    assert_eq!(status, StatusCode::OK, "{completed}");
    assert_eq!(completed["requests"][0]["outcome"], "completed");
    assert_eq!(completed["requests"][0]["id"], id);
    assert!(!completed.to_string().contains("secret body value"));
}

#[tokio::test]
async fn requests_reject_invalid_params_require_admin_and_report_unavailable_logs() {
    let fixture = Fixture::new(false);
    let token = fixture.token().await;
    let (status, _) = fixture.request(Method::GET, "/admin/requests", None, json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let missing = "/admin/requests/550e8400-e29b-41d4-a716-446655440000";
    assert_eq!(fixture.request(Method::GET, missing, None, json!({})).await.0, StatusCode::FORBIDDEN);
    assert_eq!(fixture.request(Method::GET, missing, Some(&token), json!({})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        fixture.request(Method::GET, "/admin/requests/bad", Some(&token), json!({})).await.0,
        StatusCode::BAD_REQUEST
    );
    for path in [
        "/admin/requests?limit=0",
        "/admin/requests?limit=101",
        "/admin/requests?status=other",
        "/admin/requests?before=0:not-a-uuid",
        "/admin/requests?before=1:550e8400-e29b-41d4-a716-446655440000&after=1:550e8400-e29b-41d4-a716-446655440000",
        &format!("/admin/requests?search={}", "x".repeat(257)),
    ] {
        let (status, _) = fixture.request(Method::GET, path, Some(&token), json!({})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
    }
    let (status, invalid) =
        fixture.request(Method::POST, "/admin/requests/updates", Some(&token), json!({"ids":["bad"]})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");
    let duplicate = "550e8400-e29b-41d4-a716-446655440000";
    let (status, invalid) = fixture
        .request(
            Method::POST,
            "/admin/requests/updates",
            Some(&token),
            json!({"ids":[duplicate, duplicate.to_uppercase()]}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");
    let (status, empty_updates) =
        fixture.request(Method::POST, "/admin/requests/updates", Some(&token), json!({"ids":[]})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty_updates["requests"], json!([]));
    let (status, unavailable) = fixture.request(Method::GET, "/admin/requests", Some(&token), json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(unavailable["available"], false);
    assert_eq!(unavailable["requests"], json!([]));
}
