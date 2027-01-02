//! Spending banked resets, which cannot be undone: only on a reading taken just before, one at a time, and only on
//! accounts routing may use.

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration, Utc};
use common::Server;
use proxi::auth::{Credentials, Store};
use proxi::providers::{OpenAiOAuth, Registry};
use proxi::{Gateway, Settings};
use serde_json::{Value, json};
use tower::ServiceExt;

/// A ChatGPT backend with one account's usage and banked resets.
#[derive(Clone, Default)]
struct Upstream {
    /// The `wham/usage` answer. `None` fails the reading.
    usage: Arc<Mutex<Option<Value>>>,
    /// When the banked reset expires.
    expires_in: Arc<Mutex<Option<Duration>>>,
    reads: Arc<AtomicUsize>,
    /// Readings of the banked reset list.
    lists: Arc<AtomicUsize>,
    spent: Arc<AtomicUsize>,
    /// Answers the next spend with an error that leaves open whether it went through, although it did.
    lost: Arc<AtomicBool>,
    /// Banked resets no longer listed.
    gone: Arc<AtomicUsize>,
    /// The bodies of the requests that spent one.
    redeemed: Arc<Mutex<Vec<Value>>>,
}

impl Upstream {
    fn answer(&self, usage: Option<Value>) {
        *self.usage.lock().unwrap() = usage;
    }
}

/// A week used to `percent`, resetting in five days, with `banked` resets. As ChatGPT does, it counts them applicable
/// only once the limit is reached.
fn week(percent: u64, banked: u64) -> Value {
    let limited = percent >= 100;
    let applicable = if limited { banked } else { 0 };
    json!({
        "plan_type": "pro",
        "rate_limit": {
            "allowed": !limited, "limit_reached": limited,
            "primary_window": {"used_percent": percent, "limit_window_seconds": 604_800, "reset_after_seconds": 5 * 86_400},
        },
        "rate_limit_reset_credits": {"available_count": banked, "applicable_available_count": applicable},
    })
}

async fn server(upstream: Upstream) -> Server {
    let router = Router::new()
        .route(
            "/wham/usage",
            get(|State(upstream): State<Upstream>| async move {
                upstream.reads.fetch_add(1, Ordering::SeqCst);
                let usage = upstream.usage.lock().unwrap().clone();
                match usage {
                    Some(usage) => Json(usage).into_response(),
                    None => (StatusCode::BAD_GATEWAY, Json(json!({"error":{"message":"unavailable"}}))).into_response(),
                }
            }),
        )
        .route(
            "/wham/rate-limit-reset-credits",
            get(|State(upstream): State<Upstream>| async move {
                upstream.lists.fetch_add(1, Ordering::SeqCst);
                // As many resets as the usage reading counts. Only the first, `credit-0`, which is listed last, has the
                // configured expiry.
                let banked = upstream
                    .usage
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map_or(0, |usage| usage["rate_limit_reset_credits"]["available_count"].as_u64().unwrap_or(0));
                let first = Utc::now() + upstream.expires_in.lock().unwrap().unwrap_or(Duration::days(10));
                let gone = upstream.gone.load(Ordering::SeqCst) as u64;
                let credits = (gone..gone + banked.max(1))
                    .rev()
                    .map(|index| {
                        let expires = if index == gone { first } else { Utc::now() + Duration::days(20) };
                        json!({"id":format!("credit-{index}"),"status":"available","expires_at":expires.to_rfc3339()})
                    })
                    .collect::<Vec<_>>();
                Json(json!({"credits":credits}))
            }),
        )
        .route(
            "/wham/rate-limit-reset-credits/consume",
            post(|State(upstream): State<Upstream>, Json(body): Json<Value>| async move {
                upstream.spent.fetch_add(1, Ordering::SeqCst);
                upstream.redeemed.lock().unwrap().push(body);
                if upstream.lost.swap(false, Ordering::SeqCst) {
                    upstream.gone.fetch_add(1, Ordering::SeqCst);
                    return (StatusCode::BAD_GATEWAY, "cut off").into_response();
                }
                upstream.answer(Some(week(0, 0)));
                Json(json!({"code":"reset","windows_reset":1})).into_response()
            }),
        )
        .with_state(upstream);
    common::start_with(vec![("token", common::chatgpt())], router).await
}

/// A gateway with one ChatGPT account, `chatgpt`, and these settings.
fn gateway(server: &Server, settings: &str) -> (Arc<Gateway>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("auth"));
    let mut registry = Registry::default();
    registry.register(Arc::new(OpenAiOAuth::with_endpoints(&server.url, format!("{}/token", server.url)))).unwrap();
    let credentials = Credentials { expires_at: Some(Utc::now() + Duration::days(30)), ..common::credentials("token") };
    store.insert("openai-oauth", credentials, Some("chatgpt")).unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, settings).unwrap();
    let config = proxi::config::Config::load(&path).unwrap();
    let resets = Some(dir.path().join("resets.json"));
    let settings = Settings { config, config_path: Some(path), resets, ..Settings::default() };
    (Gateway::load(registry, store, settings).unwrap(), dir)
}

/// The gateway that runs after the one in `dir` stopped.
fn restarted(server: &Server, dir: &tempfile::TempDir) -> Arc<Gateway> {
    let mut registry = Registry::default();
    registry.register(Arc::new(OpenAiOAuth::with_endpoints(&server.url, format!("{}/token", server.url)))).unwrap();
    let settings = Settings { resets: Some(dir.path().join("resets.json")), ..Settings::default() };
    Gateway::load(registry, Store::new(dir.path().join("auth")), settings).unwrap()
}

const SPEND: &str = "";

async fn ask(gateway: &Arc<Gateway>) -> StatusCode {
    let request = Request::post("/v1/responses")
        .header("content-type", "application/json")
        .body(Body::from(json!({"model":"gpt-5.4","input":"question"}).to_string()))
        .unwrap();
    gateway.router().oneshot(request).await.unwrap().status()
}

#[tokio::test]
async fn a_failed_usage_reading_keeps_the_reset_and_is_not_repeated_on_every_request() {
    let upstream = Upstream::default();
    let server = server(upstream.clone()).await;
    let (gateway, _dir) = gateway(&server, SPEND);
    upstream.answer(Some(week(100, 1)));
    gateway.read_usage(std::time::Duration::ZERO).await;
    assert!(gateway.usage("chatgpt").unwrap().summary(Utc::now()).contains("1 banked reset"));
    let reads = upstream.reads.load(Ordering::SeqCst);

    // The cached reading still shows a used-up week with a reset, but the reading taken before spending fails.
    upstream.answer(None);
    for _ in 0..3 {
        assert_eq!(ask(&gateway).await, StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 0);
    assert_eq!(upstream.reads.load(Ordering::SeqCst), reads + 1);
}

#[tokio::test]
async fn a_reset_is_spent_only_while_a_new_reading_still_calls_for_it_and_only_once() {
    let upstream = Upstream::default();
    let server = server(upstream.clone()).await;

    // The week reset elsewhere after the last reading, so the request runs without spending anything.
    let (gateway, _dir) = gateway(&server, SPEND);
    upstream.answer(Some(week(100, 1)));
    gateway.read_usage(std::time::Duration::ZERO).await;
    upstream.answer(Some(week(0, 1)));
    assert_eq!(ask(&gateway).await, StatusCode::OK);
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 0);

    // Requests that all find the account used up spend one reset between them, and all are served.
    let (gateway, _dir) = self::gateway(&server, SPEND);
    upstream.answer(Some(week(100, 1)));
    gateway.read_usage(std::time::Duration::ZERO).await;
    let statuses = futures_util::future::join_all((0..4).map(|_| ask(&gateway))).await;
    assert_eq!(statuses, [StatusCode::OK; 4]);
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_websocket_turn_spends_a_reset_as_an_http_request_does() {
    let upstream = Upstream::default();
    let server = server(upstream.clone()).await;
    let (gateway, _dir) = gateway(&server, SPEND);
    upstream.answer(Some(week(100, 1)));
    gateway.read_usage(std::time::Duration::ZERO).await;
    let proxy = common::serve(gateway.router()).await;
    let mut ws = common::connect(&proxy).await;
    common::send_event(&mut ws, json!({"type":"response.create","model":"gpt-5.4","input":"question"})).await;
    let events = common::until_done(&mut ws).await;
    assert_eq!(events.last().unwrap()["type"], "response.completed", "{events:?}");
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_expiring_reset_is_not_spent_on_a_disabled_account() {
    let upstream = Upstream::default();
    let server = server(upstream.clone()).await;
    *upstream.expires_in.lock().unwrap() = Some(Duration::minutes(3));
    upstream.answer(Some(week(80, 1)));
    let settings = |disabled: bool| format!("[accounts.chatgpt]\ndisabled = {disabled}\n");
    let (gateway, dir) = gateway(&server, &settings(true));
    gateway.read_usage(std::time::Duration::ZERO).await;
    gateway.tend_resets().await;
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 0);

    // Once the account is back in use, a reset expiring within five minutes is spent.
    std::fs::write(dir.path().join("config.toml"), settings(false)).unwrap();
    gateway.reload_config();
    gateway.tend_resets().await;
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 1);
}

/// Reference: Management Center 80a3727e. Left unnamed, the backend picks the reset, and the expiring one can lapse.
#[tokio::test]
async fn a_spend_names_the_reset_about_to_expire() {
    let upstream = Upstream::default();
    let server = server(upstream.clone()).await;
    *upstream.expires_in.lock().unwrap() = Some(Duration::minutes(3));
    upstream.answer(Some(week(80, 3)));
    let (gateway, _dir) = gateway(&server, SPEND);
    gateway.read_usage(std::time::Duration::ZERO).await;
    gateway.tend_resets().await;
    let redeemed = upstream.redeemed.lock().unwrap().clone();
    assert_eq!(redeemed.len(), 1);
    assert_eq!(redeemed[0]["credit_id"], "credit-0");
    assert!(redeemed[0]["redeem_request_id"].as_str().is_some_and(|id| !id.is_empty()));
}

#[tokio::test]
async fn a_reset_is_never_spent_while_spending_is_off() {
    let upstream = Upstream::default();
    let server = server(upstream.clone()).await;
    *upstream.expires_in.lock().unwrap() = Some(Duration::minutes(3));
    upstream.answer(Some(week(100, 1)));
    let (gateway, _dir) =
        gateway(&server, "[banked-resets]\nwhen-usage-exhausted = false\nwhen-reset-expiring = false\n");
    gateway.read_usage(std::time::Duration::ZERO).await;
    gateway.tend_resets().await;
    assert_eq!(ask(&gateway).await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn expiry_and_exhaustion_switches_work_independently() {
    let upstream = Upstream::default();
    let server = server(upstream.clone()).await;

    // With exhaustion spending off and expiry spending on:
    // exhaustion alone does not spend a reset whose expiry is days away.
    let (gateway, _dir) = gateway(&server, "[banked-resets]\nwhen-usage-exhausted = false\n");
    upstream.answer(Some(week(100, 1)));
    gateway.read_usage(std::time::Duration::ZERO).await;
    assert_eq!(ask(&gateway).await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 0);

    // Outside the last five minutes: keep it.
    let (gateway, _dir) = self::gateway(&server, SPEND);
    *upstream.expires_in.lock().unwrap() = Some(Duration::minutes(7));
    upstream.answer(Some(week(40, 1)));
    gateway.read_usage(std::time::Duration::ZERO).await;
    gateway.tend_resets().await;
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 0);

    // Inside the last five minutes but 0% used: nothing to refresh, keep it.
    let (gateway, _dir) = self::gateway(&server, SPEND);
    *upstream.expires_in.lock().unwrap() = Some(Duration::minutes(3));
    upstream.answer(Some(week(0, 1)));
    gateway.read_usage(std::time::Duration::ZERO).await;
    gateway.tend_resets().await;
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 0);

    // Inside the last five minutes with non-zero usage (40%): spend it, though ChatGPT counts no reset applicable
    // until a limit is reached.
    upstream.answer(Some(week(40, 1)));
    gateway.read_usage(std::time::Duration::ZERO).await;
    gateway.tend_resets().await;
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 1);

    // With expiry spending off and exhaustion spending on: expiring reset is kept, 100% usage spends it.
    let (gateway, _dir) = self::gateway(&server, "[banked-resets]\nwhen-reset-expiring = false\n");
    *upstream.expires_in.lock().unwrap() = Some(Duration::minutes(3));
    upstream.answer(Some(week(40, 1)));
    gateway.read_usage(std::time::Duration::ZERO).await;
    gateway.tend_resets().await;
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn the_reset_list_is_read_again_only_when_its_count_changes_or_a_reset_is_spent() {
    let upstream = Upstream::default();
    let server = server(upstream.clone()).await;
    let (gateway, _dir) = gateway(&server, SPEND);
    upstream.answer(Some(week(40, 1)));
    gateway.read_usage(std::time::Duration::ZERO).await;
    gateway.read_usage(std::time::Duration::ZERO).await;
    assert_eq!(upstream.lists.load(Ordering::SeqCst), 1);
    assert_eq!(gateway.usage("chatgpt").unwrap().resets.len(), 1);

    // A new grant changes the count the usage reading reports.
    upstream.answer(Some(week(40, 2)));
    gateway.read_usage(std::time::Duration::ZERO).await;
    assert_eq!(upstream.lists.load(Ordering::SeqCst), 2);

    // Nothing is listed while no reset is about to expire, and a spend lists them fresh first.
    gateway.tend_resets().await;
    assert_eq!(upstream.lists.load(Ordering::SeqCst), 2);
    *upstream.expires_in.lock().unwrap() = Some(Duration::minutes(3));
    upstream.answer(Some(week(40, 1)));
    gateway.read_usage(std::time::Duration::ZERO).await;
    gateway.tend_resets().await;
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 1);
    assert!(upstream.lists.load(Ordering::SeqCst) >= 4);
}

#[tokio::test]
async fn a_spend_whose_answer_was_lost_is_asked_for_again_and_no_other_is_spent_also_after_a_restart() {
    let upstream = Upstream::default();
    let server = server(upstream.clone()).await;
    *upstream.expires_in.lock().unwrap() = Some(Duration::minutes(3));
    upstream.answer(Some(week(80, 2)));
    upstream.lost.store(true, Ordering::SeqCst);
    let (first, dir) = gateway(&server, SPEND);
    first.read_usage(std::time::Duration::ZERO).await;
    first.tend_resets().await;
    drop(first);

    // `credit-0` is gone from the list, and `credit-1` now expires as soon. Only `credit-0` may be asked for.
    let second = restarted(&server, &dir);
    second.read_usage(std::time::Duration::ZERO).await;
    second.tend_resets().await;
    let asked = upstream.redeemed.lock().unwrap().clone();
    assert_eq!(asked.iter().map(|body| body["credit_id"].as_str().unwrap()).collect::<Vec<_>>(), ["credit-0"; 2]);
    assert_eq!(asked[0]["redeem_request_id"], asked[1]["redeem_request_id"]);
    drop(second);

    // The second answer settled it. The reading may still lag, so the next reset waits.
    upstream.answer(Some(week(80, 1)));
    let third = restarted(&server, &dir);
    third.read_usage(std::time::Duration::ZERO).await;
    third.tend_resets().await;
    assert_eq!(upstream.spent.load(Ordering::SeqCst), 2);
}
