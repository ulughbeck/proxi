use std::sync::Arc;

use axum::{Json, Router, routing::get};
use futures_util::StreamExt;
use proxi::auth::{Credentials, Store};
use proxi::diagnostics::{CheckReport, check_all, check_set};
use proxi::providers::{Kind, PreparedRequest, Provider, Registry, Request};
use proxi::{Error, Result};
use serde_json::{Value, json};
use tempfile::tempdir;

struct TestProvider;

impl Provider for TestProvider {
    fn id(&self) -> &'static str {
        "test"
    }
    fn kind(&self) -> Kind {
        Kind::ApiKey
    }
    fn format(&self) -> proxi::ir::Upstream {
        proxi::ir::Upstream::Responses
    }
    fn accepts_model(&self, _: &str) -> bool {
        true
    }
    fn prepare(&self, _: Request<'_>, _: &Credentials) -> Result<PreparedRequest> {
        panic!("diagnostics must not prepare inference requests")
    }
    fn check<'a>(
        &'a self,
        _: &'a wreq::Client,
        _: &'a Credentials,
    ) -> futures_util::future::BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async { Ok(vec!["account check succeeded".into()]) })
    }
    fn read_usage<'a>(
        &'a self,
        _: &'a wreq::Client,
        _: &'a Credentials,
        _: Option<&'a proxi::usage::Usage>,
    ) -> futures_util::future::BoxFuture<'a, Result<Option<proxi::usage::Usage>>> {
        Box::pin(async { Err(Error::InvalidRequest("usage endpoint unavailable".into())) })
    }
    fn import_credentials(&self, _: Value) -> Result<Credentials> {
        Credentials::api_key("secret-test-key")
    }
}

async fn models() -> Json<Value> {
    Json(json!({"data": [{"id": "model-a"}, {"id": "model-b"}]}))
}

#[tokio::test]
async fn check_results_are_serializable_and_keep_usage_errors_as_warnings() {
    let temp = tempdir().unwrap();
    let store = Store::new(temp.path());
    store.insert("test", Credentials::api_key("secret-test-key").unwrap(), Some("account-a")).unwrap();
    let mut registry = Registry::default();
    registry.register(Arc::new(TestProvider)).unwrap();

    let app = Router::new().route("/healthz", get(|| async { "ok" })).route("/v1/models", get(models));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let report = check_all(&registry, &store, &[], address, None).await.unwrap();
    assert!(!report.has_problems());
    assert!(
        report
            .checks
            .iter()
            .any(|result| result.name == "proxy server" && result.lines[0] == "running, 2 models served")
    );
    let account = report.checks.iter().find(|result| result.name == "account-a").unwrap();
    assert_eq!(account.problem, None);
    assert!(account.lines.contains(&"account check succeeded".into()));
    assert!(account.lines.iter().any(|line| line.starts_with("usage unreadable: usage endpoint unavailable")));

    let serialized = serde_json::to_string(&CheckReport { checks: report.checks.clone() }).unwrap();
    assert!(!serialized.contains("secret-test-key"));
    assert!(serde_json::from_str::<CheckReport>(&serialized).is_ok());
}

#[tokio::test]
async fn account_and_proxy_failures_are_results_without_a_terminal() {
    let temp = tempdir().unwrap();
    let store = Store::new(temp.path());
    store.insert("missing-provider", Credentials::api_key("secret-test-key").unwrap(), Some("broken")).unwrap();
    let registry = Registry::default();
    let address = "127.0.0.1:1".parse().unwrap();

    let checks = check_set(&registry, &store, &[], address, None).await.unwrap();
    let names = checks.names.clone();
    let results = checks.collect::<Vec<_>>().await;
    assert_eq!(names, ["proxy server", "broken"]);
    assert!(results[0].problem.as_deref().unwrap().contains("not running"));
    assert!(results[1].problem.as_deref().unwrap().contains("unknown provider"));

    let empty = Store::new(temp.path().join("empty"));
    let report = check_all(&registry, &empty, &[], address, None).await.unwrap();
    assert!(report.has_problems());
    assert_eq!(report.checks[1].name, "accounts");
    assert_eq!(report.checks[1].problem.as_deref(), Some("none saved; run `proxi login` to add one"));
}
