use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use proxi::auth::Store;
use proxi::observability::{Caller, LogStore, Outcome, Trace};
use proxi::providers::{Operation, Registry};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};
use tower::ServiceExt;
use tracing_subscriber::prelude::*;

struct Fixture {
    gateway: Arc<Gateway>,
    logs: Option<LogStore>,
    cookie: Mutex<Option<String>>,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new(logs: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        proxi::config::Config::create_default(&path).unwrap();
        let mut config = proxi::config::Config::load(&path).unwrap();
        config.dashboard.password = Some(proxi::auth::Secret::new("test-dashboard-password"));
        let logs = logs.then(|| LogStore::open(&dir.path().join("logs.sqlite"), &config.observability).unwrap());
        let gateway = Gateway::load(
            Registry::builtins(),
            Store::new(dir.path().join("auth")),
            Settings { config, config_path: Some(path), logs: logs.clone(), ..Settings::default() },
        )
        .unwrap();
        Self { gateway, logs, cookie: Mutex::new(None), _dir: dir }
    }

    async fn request(
        &self,
        path: &str,
        token: Option<&str>,
        peer: &str,
        host: &str,
        headers: &[(&str, &str)],
        method: Method,
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        let mut request =
            Request::builder().method(method).uri(path).header("host", host).header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("x-proxi-admin", token);
        }
        let cookie = self.cookie.lock().unwrap().clone();
        if let Some(cookie) = cookie {
            request = request.header("cookie", cookie);
        }
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let body = if path == "/admin/session" { r#"{"password":"test-dashboard-password"}"# } else { "{}" };
        let mut request = request.body(Body::from(body)).unwrap();
        request.extensions_mut().insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        let response = self.gateway.router().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, headers, serde_json::from_slice(&bytes).unwrap())
    }

    async fn token(&self) -> String {
        let (status, headers, value) =
            self.request("/admin/session", None, "127.0.0.1:1234", "127.0.0.1:7769", &[], Method::POST).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let cookie = headers["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
        *self.cookie.lock().unwrap() = Some(cookie);
        let (status, headers, value) =
            self.request("/admin/bootstrap", None, "127.0.0.1:1234", "127.0.0.1:7769", &[], Method::GET).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(headers["cache-control"], "no-store");
        value["token"].as_str().unwrap().into()
    }
}

#[tokio::test]
async fn dashboard_checks_reach_the_proxy_and_report_missing_accounts() {
    let fixture = Fixture::new(false);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = fixture.gateway.router();
    let server = tokio::spawn(async move {
        axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
    });
    let token = fixture.token().await;
    let (status, _, report) =
        fixture.request("/admin/doctor", Some(&token), "127.0.0.1:1", &address.to_string(), &[], Method::POST).await;
    server.abort();
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["checks"][0]["name"], "proxy server");
    assert!(report["checks"][0]["problem"].is_null());
    assert_eq!(report["checks"][1]["name"], "accounts");
    assert!(report["checks"][1]["problem"].as_str().unwrap().contains("none saved"));
}

#[tokio::test]
async fn management_requires_a_local_origin_and_a_token_for_reading_and_writing() {
    let fixture = Fixture::new(false);
    let token = fixture.token().await;
    let denied = [
        ("192.168.1.10:1234", "127.0.0.1:7769", vec![]),
        ("127.0.0.1:1234", "rebound.example:7769", vec![]),
        ("127.0.0.1:1234", "127.0.0.1:7769", vec![("origin", "http://evil.example")]),
        ("127.0.0.1:1234", "127.0.0.1:7769", vec![("sec-fetch-site", "cross-site")]),
        ("127.0.0.1:1234", "127.0.0.1:7769", vec![("sec-fetch-site", "same-site")]),
        ("127.0.0.1:1234", "127.0.0.1:7769", vec![("x-forwarded-for", "192.168.1.10")]),
    ];
    for (peer, host, headers) in denied {
        for path in ["/admin/bootstrap", "/admin/overview"] {
            let (status, _, value) = fixture.request(path, Some(&token), peer, host, &headers, Method::GET).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {value}");
        }
    }
    for method in [Method::GET, Method::POST] {
        let path = if method == Method::GET { "/admin/overview" } else { "/admin/accounts" };
        let (status, _, _) = fixture
            .request(
                path,
                None,
                "127.0.0.1:1234",
                "127.0.0.1:7769",
                &[("authorization", "Bearer inference-key")],
                method,
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let (status, _, _) = fixture
        .request(
            "/admin/overview",
            Some(&token),
            "127.0.0.1:1234",
            "127.0.0.1:7769",
            &[("origin", "http://127.0.0.1:7769"), ("sec-fetch-site", "same-origin")],
            Method::GET,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!fixture._dir.path().join("auth").exists());
}

#[tokio::test]
async fn an_empty_dashboard_is_honest_and_does_not_make_provider_requests() {
    let fixture = Fixture::new(false);
    let token = fixture.token().await;
    let (status, _, overview) =
        fixture.request("/admin/overview", Some(&token), "127.0.0.1:1", "localhost:7769", &[], Method::GET).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(overview["account_count"], 0);
    assert_eq!(overview["enabled_count"], 0);
    assert!(overview["stats"]["groups"].as_array().unwrap().is_empty());
    let (_, _, providers) =
        fixture.request("/admin/providers", Some(&token), "127.0.0.1:1", "localhost:7769", &[], Method::GET).await;
    assert_eq!(providers["providers"].as_array().unwrap().len(), 8);
    assert!(providers["accounts"].as_array().unwrap().is_empty());
    for path in [
        "/admin/overview?since=invalid",
        "/admin/logs?limit=0",
        "/admin/logs?after=-1",
        "/admin/logs?before=0",
        "/admin/logs?after=1&before=2",
        "/admin/logs?level=verbose",
        &format!("/admin/logs?search={}", "x".repeat(257)),
    ] {
        let (status, _, _) =
            fixture.request(path, Some(&token), "127.0.0.1:1", "localhost:7769", &[], Method::GET).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
    }
    let (_, _, unavailable) =
        fixture.request("/admin/logs?before=12", Some(&token), "127.0.0.1:1", "localhost:7769", &[], Method::GET).await;
    assert_eq!(unavailable["available"], false);
    assert_eq!(unavailable["lines"], json!([]));
    assert_eq!(unavailable["has_more"], false);
    assert_eq!(unavailable["has_older"], false);
}

#[tokio::test]
async fn dashboard_log_pages_filter_the_stored_history_and_have_exact_boundaries() {
    let fixture = Fixture::new(true);
    let logs = fixture.gateway_logs();
    let subscriber = tracing_subscriber::registry().with(logs.layer());
    tracing::subscriber::with_default(subscriber, || {
        tracing::info_span!("request", request_id = "req_search_token").in_scope(|| {
            tracing::info!(message = "request marker");
        });
        tracing::info!(message = "old zero");
        tracing::warn!(message = "old one");
        tracing::info!(message = "middle two", tag = "alpha_beta");
        tracing::error!(message = "middle three");
        tracing::warn!(message = "newest % marker");
        tracing::info!(message = "newest five");
    });
    logs.flush().await.unwrap();
    let token = fixture.token().await;
    let fetch = |path: String| {
        let fixture = &fixture;
        let token = &token;
        async move { fixture.request(&path, Some(token), "127.0.0.1:1", "localhost:7769", &[], Method::GET).await }
    };

    let (status, _, tail) = fetch("/admin/logs?limit=2".into()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tail["lines"].as_array().unwrap().len(), 2);
    assert_eq!(tail["lines"][0]["fields"]["message"], "newest % marker");
    assert_eq!(tail["has_more"], false);
    assert_eq!(tail["has_older"], true);
    let first_id = tail["lines"][0]["id"].as_i64().unwrap();
    let last_id = tail["lines"][1]["id"].as_i64().unwrap();

    let (status, _, middle) = fetch(format!("/admin/logs?before={first_id}&limit=2")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(middle["lines"].as_array().unwrap().len(), 2);
    assert_eq!(middle["lines"][1]["fields"]["message"], "middle three");
    assert_eq!(middle["has_older"], true);
    let middle_first_id = middle["lines"][0]["id"].as_i64().unwrap();
    let (status, _, oldest) = fetch(format!("/admin/logs?before={middle_first_id}&limit=2")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(oldest["lines"].as_array().unwrap().len(), 2);
    assert_eq!(oldest["lines"][0]["fields"]["message"], "old zero");
    assert_eq!(oldest["has_older"], true);
    let (status, _, oldest_line) = fetch(format!("/admin/logs?before={}&limit=2", oldest["lines"][0]["id"])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(oldest_line["lines"].as_array().unwrap().len(), 1);
    assert_eq!(oldest_line["lines"][0]["request_id"], "req_search_token");
    assert_eq!(oldest_line["has_older"], false);

    let (status, _, forward) = fetch(format!("/admin/logs?after={last_id}&limit=2")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(forward["lines"].as_array().unwrap().is_empty());
    assert_eq!(forward["has_more"], false);
    let (status, _, from_oldest) = fetch(format!("/admin/logs?after={}&limit=2", oldest["lines"][1]["id"])).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(from_oldest["lines"][0]["fields"]["message"], "middle two");
    assert_eq!(from_oldest["has_more"], true);
    let second_cursor = from_oldest["lines"][1]["id"].as_i64().unwrap();
    let (status, _, forward_tail) = fetch(format!("/admin/logs?after={second_cursor}&limit=2")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(forward_tail["lines"].as_array().unwrap().len(), 2);
    assert_eq!(forward_tail["lines"][0]["fields"]["message"], "newest % marker");
    assert_eq!(forward_tail["has_more"], false);

    let (status, _, warning) = fetch("/admin/logs?level=wArN&limit=1".into()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(warning["lines"][0]["fields"]["message"], "newest % marker");
    assert_eq!(warning["has_older"], true);
    let (status, _, percent) = fetch("/admin/logs?search=%25&limit=10".into()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(percent["lines"].as_array().unwrap().len(), 1);
    let (status, _, underscore) = fetch("/admin/logs?search=_&limit=10".into()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(underscore["lines"].as_array().unwrap().len(), 2);
    assert!(underscore["lines"].as_array().unwrap().iter().any(|line| line["fields"]["message"] == "middle two"));
    assert!(underscore["lines"].as_array().unwrap().iter().any(|line| line["request_id"] == "req_search_token"));
    let (status, _, request_id) = fetch("/admin/logs?search=req_search_token&limit=1".into()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(request_id["lines"].as_array().unwrap().len(), 1);
    assert_eq!(request_id["lines"][0]["request_id"], "req_search_token");
}

#[tokio::test]
async fn dashboard_stats_and_log_cursors_use_the_existing_request_log() {
    let fixture = Fixture::new(true);
    let logs = fixture.gateway_logs();
    let trace = Trace::new(Some(logs.clone()), Caller::default(), "/v1/responses".into(), None);
    trace.request(&json!({"model":"gpt-5.4"}), Operation::Generate, None);
    trace.finish(Outcome::Completed);
    let subscriber = tracing_subscriber::registry().with(logs.layer());
    tracing::subscriber::with_default(subscriber, || {
        tracing::info!("First test line");
        tracing::warn!("Second test line");
    });
    logs.flush().await.unwrap();
    let token = fixture.token().await;
    let (status, _, overview) =
        fixture.request("/admin/overview", Some(&token), "127.0.0.1:1", "localhost:7769", &[], Method::GET).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(overview["stats"]["groups"][0]["requests"], 1);
    let (_, _, first) = fixture
        .request("/admin/logs?after=0&limit=1", Some(&token), "127.0.0.1:1", "localhost:7769", &[], Method::GET)
        .await;
    assert_eq!(first["lines"].as_array().unwrap().len(), 1);
    assert_eq!(first["has_more"], true);
    let cursor = first["lines"][0]["id"].as_i64().unwrap();
    let (_, _, next) = fixture
        .request(
            &format!("/admin/logs?after={cursor}&limit=10"),
            Some(&token),
            "127.0.0.1:1",
            "localhost:7769",
            &[],
            Method::GET,
        )
        .await;
    assert_eq!(next["lines"].as_array().unwrap().len(), 1);
    assert!(next["lines"][0]["id"].as_i64().unwrap() > cursor);
    assert_eq!(next["has_more"], false);
    logs.flush().await.unwrap();
    assert_eq!(
        proxi::observability::Database::open(logs.path()).unwrap().requests(&Default::default()).unwrap().len(),
        1
    );
}

impl Fixture {
    fn gateway_logs(&self) -> LogStore {
        self.logs.as_ref().unwrap().clone()
    }
}
