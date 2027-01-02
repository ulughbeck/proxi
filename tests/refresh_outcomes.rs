//! A refresh whose outcome is unknown must not send the same refresh token twice, and Sign in with ChatGPT's renewal
//! window and loosely typed `expires_in` are honored.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use chrono::{Duration, Utc};
use common::{credentials, serve, store};
use proxi::auth::oauth::is_unknown_outcome;
use proxi::auth::{Account, Credentials, Secret};
use proxi::providers::{OpenAiSiwc, Provider};
use serde_json::{Value, json};

fn expired(refresh: &str) -> Credentials {
    Credentials {
        refresh_token: Some(Secret::new(refresh)),
        expires_at: Some(Utc::now() - Duration::minutes(1)),
        client_id: Some("app_issued".into()),
        ..credentials("old")
    }
}

/// A token endpoint that answers every request with `reply` and counts the requests.
async fn endpoint(
    reply: impl Fn(&str) -> axum::response::Response + Clone + Send + Sync + 'static,
) -> (common::Server, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let router = Router::new().route(
        "/token",
        post({
            let hits = hits.clone();
            move |body: String| async move {
                hits.fetch_add(1, Ordering::SeqCst);
                reply(&body)
            }
        }),
    );
    (serve(router).await, hits)
}

fn tokens(access: &str, extra: Value) -> axum::response::Response {
    let mut body = json!({"access_token":access,"refresh_token":"rotated","expires_in":3600});
    body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    axum::Json(body).into_response()
}

fn account(url: &str, dir: &tempfile::TempDir, credentials: Credentials) -> Arc<Account> {
    let provider = Arc::new(OpenAiSiwc::with_endpoints(url, format!("{url}/token")));
    let store = store(dir);
    let record = store.insert(provider.id(), credentials, Some("plan")).unwrap();
    Arc::new(Account::new(record, provider, store))
}

/// The user signs in again: the saved login is replaced.
fn sign_in_again(dir: &tempfile::TempDir, credentials: Credentials) {
    let store = store(dir);
    store.remove("plan").unwrap();
    store.insert("openai-siwc", credentials, Some("plan")).unwrap();
}

#[tokio::test]
async fn a_server_error_is_not_retried_with_the_same_token() {
    let (server, hits) = endpoint(|body| {
        if body.contains("refresh_token=fresh") {
            tokens("renewed", json!({}))
        } else {
            StatusCode::BAD_GATEWAY.into_response()
        }
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let account = account(&server.url, &dir, expired("refresh"));
    let client = proxi::gateway::http_client().unwrap();
    let first = account.credentials(&client, None).await.unwrap_err();
    assert!(is_unknown_outcome(&first), "{first}");
    assert!(first.to_string().contains("sign in"), "{first}");
    let second = account.credentials(&client, None).await.unwrap_err();
    assert!(is_unknown_outcome(&second), "{second}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // New credentials lift the latch.
    sign_in_again(&dir, expired("fresh"));
    let renewed = account.credentials(&client, None).await.unwrap();
    assert_eq!(renewed.access_token.expose(), "renewed");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn an_unreadable_success_is_not_retried_with_the_same_token() {
    let (server, hits) = endpoint(|_| (StatusCode::OK, "not json").into_response()).await;
    let dir = tempfile::tempdir().unwrap();
    let account = account(&server.url, &dir, expired("refresh"));
    let client = proxi::gateway::http_client().unwrap();
    for _ in 0..2 {
        let error = account.credentials(&client, None).await.unwrap_err();
        assert!(is_unknown_outcome(&error), "{error}");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_dropped_connection_after_sending_is_not_retried_with_the_same_token() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    tokio::spawn({
        let hits = hits.clone();
        async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                hits.fetch_add(1, Ordering::SeqCst);
                // Read the request, then hang up without an answer.
                let mut buffer = [0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buffer).await;
                drop(stream);
            }
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let account = account(&url, &dir, expired("refresh"));
    let client = proxi::gateway::http_client().unwrap();
    for _ in 0..2 {
        let error = account.credentials(&client, None).await.unwrap_err();
        assert!(is_unknown_outcome(&error), "{error}");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_failed_connection_is_tried_again() {
    // Nothing listens on the port, so no request ever leaves.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let account = account(&format!("http://127.0.0.1:{port}"), &dir, expired("refresh"));
    let client = proxi::gateway::http_client().unwrap();
    let first = account.credentials(&client, None).await.unwrap_err();
    assert!(!is_unknown_outcome(&first), "{first}");
    assert!(matches!(first, proxi::Error::Transport(_)), "{first}");

    // The endpoint comes up on that port: the same token is sent and works.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    tokio::spawn(async move {
        let router = Router::new().route("/token", post(|| async { tokens("renewed", json!({})) }));
        axum::serve(listener, router).await.unwrap();
    });
    let renewed = account.credentials(&client, None).await.unwrap();
    assert_eq!(renewed.access_token.expose(), "renewed");
}

#[tokio::test]
async fn the_renewal_window_holds_for_forced_refreshes() {
    let later = (Utc::now() + Duration::hours(1)).to_rfc3339();
    let (server, hits) = endpoint(move |_| tokens("renewed", json!({"earliest_refresh_at": later}))).await;
    let provider = OpenAiSiwc::with_endpoints(&server.url, format!("{}/token", server.url));
    let client = proxi::gateway::http_client().unwrap();
    let renewed = provider.refresh(&client, &expired("refresh"), false).await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // The bound survives the saved file, and neither a plain nor a forced refresh sends anything before it.
    let saved: Credentials = serde_json::from_value(serde_json::to_value(&renewed).unwrap()).unwrap();
    for force in [false, true] {
        let skipped = provider.refresh(&client, &saved, force).await.unwrap();
        assert_eq!(skipped.access_token.expose(), "renewed");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Past the bound, the refresh goes out.
    let mut due = saved;
    due.issued.as_mut().unwrap().earliest_refresh_at = Some(Utc::now() - Duration::seconds(1));
    provider.refresh(&client, &due, true).await.unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn expires_in_may_be_a_string_or_a_whole_float() {
    let provider_for = |url: &str| OpenAiSiwc::with_endpoints(url, format!("{url}/token"));
    let client = proxi::gateway::http_client().unwrap();
    for (value, seconds) in [
        (json!("3600"), Some(3600)),
        (json!(3600.0), Some(3600)),
        (json!(" 7200.0 "), Some(7200)),
        (json!(1.5), None),
        (json!("soon"), None),
        (json!(-5), None),
        (json!(1e300), None),
        (json!("99999999999999999999"), None),
    ] {
        let (server, _) = endpoint({
            let value = value.clone();
            move |_| tokens("renewed", json!({"expires_in": value}))
        })
        .await;
        let renewed = provider_for(&server.url).refresh(&client, &expired("refresh"), false).await.unwrap();
        let expected = seconds.map(|seconds| Utc::now() + Duration::seconds(seconds));
        match (renewed.expires_at, expected) {
            (Some(at), Some(expected)) => assert!((at - expected).num_seconds().abs() < 5, "{value}"),
            (None, None) => {}
            (at, _) => panic!("{value}: expires_at {at:?}"),
        }
    }
}

#[tokio::test]
async fn a_refresh_nobody_waits_for_any_more_still_saves_its_tokens() {
    let asked = Arc::new(tokio::sync::Notify::new());
    let answer = Arc::new(tokio::sync::Notify::new());
    let router = Router::new().route(
        "/token",
        post({
            let (asked, answer) = (asked.clone(), answer.clone());
            move || async move {
                asked.notify_one();
                answer.notified().await;
                tokens("renewed", json!({}))
            }
        }),
    );
    let server = serve(router).await;
    let dir = tempfile::tempdir().unwrap();
    let account = account(&server.url, &dir, expired("refresh"));
    let client = proxi::gateway::http_client().unwrap();

    // The client hangs up once the token endpoint has the request, which drops the future of its request.
    tokio::select! {
        _ = account.credentials(&client, None) => panic!("the endpoint has not answered yet"),
        () = asked.notified() => {}
    }
    answer.notify_one();
    assert_eq!(account.credentials(&client, None).await.unwrap().access_token.expose(), "renewed");
    let saved = store(&dir).read("plan").unwrap().credentials;
    assert_eq!(saved.refresh_token.unwrap().expose(), "rotated");
}
