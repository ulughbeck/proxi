//! Which Claude reset grant proxi spends on its own. A spent grant cannot be undone.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use chrono::{Duration, Utc};
use common::{call, claude, claude_profile, start_with};
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct Claude {
    /// The `cedar_ember` grants, as the usage endpoint lists them.
    grants: Arc<Mutex<Vec<Value>>>,
    /// Utilization of the week, in percent.
    week: Arc<Mutex<f64>>,
    /// Utilization of the five-hour session, in percent.
    session: Arc<Mutex<f64>>,
    claimed: Arc<Mutex<Vec<String>>>,
    /// Whether the usage endpoint fails once a grant has been spent.
    fail_after_spend: Arc<AtomicBool>,
    spent: Arc<AtomicBool>,
    /// Whether the usage endpoint keeps reporting the old utilization after a grant is spent.
    lagging: Arc<AtomicBool>,
}

async fn usage(State(claude): State<Claude>, RawQuery(query): RawQuery) -> axum::response::Response {
    if claude.fail_after_spend.load(Ordering::SeqCst) && claude.spent.load(Ordering::SeqCst) {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    let week = *claude.week.lock().unwrap();
    let session = *claude.session.lock().unwrap();
    if query.is_some_and(|query| query.contains("cedar_ember=1")) {
        let grants = claude.grants.lock().unwrap().clone();
        return Json(json!({"cedar_ember":{"eligible":true,"at_limit":week >= 100.0 || session >= 100.0,
            "next_grant_id":"first","grants":grants}}))
        .into_response();
    }
    Json(json!({
        "five_hour":{"utilization":session,"resets_at":(Utc::now() + Duration::hours(3)).to_rfc3339()},
        "seven_day":{"utilization":week,"resets_at":(Utc::now() + Duration::days(5)).to_rfc3339()},
    }))
    .into_response()
}

async fn server(state: &Claude) -> common::Server {
    let routes = axum::Router::new()
        .route("/api/oauth/usage", get(usage))
        .route(
            "/api/organizations/11111111-2222-3333-4444-555555555555/reset_rate_limits",
            post(|State(claude): State<Claude>, Json(body): Json<Value>| async move {
                let id = body["grant_id"].as_str().unwrap().to_string();
                // A grant is spent for good, and gives back only what its type refreshes.
                let grant = claude.grants.lock().unwrap().iter().find(|grant| grant["id"] == id.as_str()).cloned();
                let grant = grant.expect("a listed grant");
                claude.grants.lock().unwrap().retain(|other| other["id"] != id.as_str());
                claude.claimed.lock().unwrap().push(id);
                claude.spent.store(true, Ordering::SeqCst);
                // A grant without a `type` refreshes what `gives` says, which the listing does not show.
                let kind = grant["gives"].as_str().or(grant["type"].as_str()).unwrap_or("full");
                if claude.lagging.load(Ordering::SeqCst) {
                    return Json(json!({"result":"reset"}));
                }
                if kind != "session" {
                    *claude.week.lock().unwrap() = 0.0;
                }
                if kind != "weekly" {
                    *claude.session.lock().unwrap() = 0.0;
                }
                Json(json!({"result":"reset"}))
            }),
        )
        .with_state(state.clone())
        .merge(claude_profile());
    start_with(vec![("claude", claude())], routes).await
}

fn grant(id: &str, extra: Value) -> Value {
    let mut grant = json!({"id":id,"resets_total":1,"resets_left":1,"usable_now":true,"use_requires_limit":false});
    grant.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    grant
}

async fn ask(gateway: &Arc<proxi::Gateway>) -> StatusCode {
    let body = json!({"model":"claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"question"}]});
    call(gateway, "/v1/messages", body).await.0
}

const SPEND: &str = "[banked-resets]\nbefore-expiry-above = 0.70\n";

async fn setup(grants: Vec<Value>, week: f64) -> (Claude, common::Server, Arc<proxi::Gateway>, tempfile::TempDir) {
    setup_with(grants, week, 10.0).await
}

async fn setup_with(
    grants: Vec<Value>,
    week: f64,
    session: f64,
) -> (Claude, common::Server, Arc<proxi::Gateway>, tempfile::TempDir) {
    let state = Claude::default();
    *state.grants.lock().unwrap() = grants;
    *state.week.lock().unwrap() = week;
    *state.session.lock().unwrap() = session;
    let upstream = server(&state).await;
    let (gateway, dir) = common::gateway(&upstream, &[("anthropic-oauth", "claude")], SPEND);
    gateway.read_usage(std::time::Duration::ZERO).await;
    (state, upstream, gateway, dir)
}

#[tokio::test]
async fn an_expiring_grant_is_the_one_spent_before_it_is_lost() {
    // `first` is the upstream's recommendation and never expires, but `soon` is the one about to be lost.
    let soon = (Utc::now() + Duration::minutes(3)).to_rfc3339();
    let (state, _upstream, gateway, _dir) =
        setup(vec![grant("first", json!({})), grant("soon", json!({"ends_at":soon}))], 80.0).await;
    gateway.tend_resets().await;
    assert_eq!(*state.claimed.lock().unwrap(), ["soon"]);
}

#[tokio::test]
async fn a_used_up_week_is_reset_by_a_grant_that_can_clear_it() {
    let grants = vec![
        // These cannot clear a used-up week: one gives back a model's weekly limit, one refills nothing, and one
        // is for the five-hour session.
        grant("first", json!({"gives_back_weekly":true,"type":"weekly","percent_used":{"seven_day_fable":40}})),
        grant("empty", json!({"gives_back_weekly":true,"percent_used":{"seven_day_fable":0}})),
        grant("session", json!({"type":"session"})),
        grant("week", json!({"type":"weekly"})),
    ];
    let (state, _upstream, gateway, _dir) = setup(grants, 100.0).await;
    assert_eq!(ask(&gateway).await, StatusCode::OK);
    assert_eq!(*state.claimed.lock().unwrap(), ["week"]);
}

#[tokio::test]
async fn no_grant_is_spent_when_none_can_clear_the_used_up_week() {
    let grants = vec![
        grant("model", json!({"gives_back_weekly":true,"percent_used":{"seven_day_fable":40}})),
        grant("empty", json!({"gives_back_weekly":true,"percent_used":{"seven_day_fable":0,"x":0}})),
        grant("session", json!({"type":"session"})),
    ];
    let (state, _upstream, gateway, _dir) = setup(grants, 100.0).await;
    assert_eq!(ask(&gateway).await, StatusCode::TOO_MANY_REQUESTS);
    assert!(state.claimed.lock().unwrap().is_empty());
}

/// An end date this many minutes away, inside the five minutes before expiry in which proxi spends a grant.
fn ends_in(minutes: i64) -> Value {
    json!({"ends_at":(Utc::now() + Duration::minutes(minutes)).to_rfc3339()})
}

#[tokio::test]
async fn an_expiring_grant_must_refresh_a_limit_that_is_full_enough_and_the_one_about_to_lapse_goes_first() {
    // The week is 80% used and the session 10%. Spending the others would waste them: the model grant refreshes no
    // shared limit, and the session grant refreshes a limit that is nearly unused.
    let grants = vec![
        grant("model", json!({"gives_back_weekly":true,"type":"weekly","percent_used":{"seven_day_fable":40}})),
        grant("session", json!({"type":"session"})),
    ];
    let grants = grants.into_iter().zip([2, 3]).map(|(mut grant, minutes)| {
        grant.as_object_mut().unwrap().extend(ends_in(minutes).as_object().unwrap().clone());
        grant
    });
    let (state, _upstream, gateway, _dir) = setup(grants.collect(), 80.0).await;
    gateway.tend_resets().await;
    assert!(state.claimed.lock().unwrap().is_empty());

    // The grant about to lapse goes first, even when it is the broader one.
    let grants = vec![
        grant("week", json!({"type":"weekly","ends_at":ends_in(4)["ends_at"]})),
        grant("full", json!({"type":"full","ends_at":ends_in(2)["ends_at"]})),
    ];
    let (state, _upstream, gateway, _dir) = setup(grants, 80.0).await;
    gateway.tend_resets().await;
    assert_eq!(*state.claimed.lock().unwrap(), ["full"]);

    // With the same expiry, the narrower grant goes first.
    let at = ends_in(3)["ends_at"].clone();
    let grants =
        vec![grant("full", json!({"type":"full","ends_at":at})), grant("week", json!({"type":"weekly","ends_at":at}))];
    let (state, _upstream, gateway, _dir) = setup(grants, 80.0).await;
    gateway.tend_resets().await;
    assert_eq!(*state.claimed.lock().unwrap(), ["week"]);
}

#[tokio::test]
async fn a_used_up_week_spends_the_narrowest_grant_that_clears_it() {
    let grants = vec![grant("full", json!({"type":"full"})), grant("week", json!({"type":"weekly"}))];
    let (state, _upstream, gateway, _dir) = setup(grants, 100.0).await;
    assert_eq!(ask(&gateway).await, StatusCode::OK);
    assert_eq!(*state.claimed.lock().unwrap(), ["week"]);
}

#[tokio::test]
async fn a_weekly_grant_leaves_a_used_up_session_in_place_even_when_the_next_reading_fails() {
    // The session is used up and the week is 80% used, so a weekly grant about to expire is spent. It refreshes the
    // week only. The reading taken after it fails, so proxi must not assume the session is clear as well.
    let grants = vec![grant("week", json!({"type":"weekly","ends_at":ends_in(4)["ends_at"]}))];
    let (state, _upstream, gateway, _dir) = setup_with(grants, 80.0, 100.0).await;
    state.fail_after_spend.store(true, Ordering::SeqCst);
    gateway.tend_resets().await;
    assert_eq!(*state.claimed.lock().unwrap(), ["week"]);
    let reading = gateway.usage("claude").unwrap();
    assert!(reading.windows.iter().all(|window| window.used >= 1.0), "{reading:?}");
    assert_eq!(reading.windows.len(), 1);
    // With extra usage off, the account stays out of rotation, and nothing more is spent on it.
    assert_eq!(ask(&gateway).await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(state.claimed.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_full_grant_clears_every_window_when_the_next_reading_fails() {
    let grants = vec![grant("full", json!({"type":"full","ends_at":ends_in(4)["ends_at"]}))];
    let (state, _upstream, gateway, _dir) = setup_with(grants, 80.0, 100.0).await;
    state.fail_after_spend.store(true, Ordering::SeqCst);
    gateway.tend_resets().await;
    assert_eq!(*state.claimed.lock().unwrap(), ["full"]);
    assert!(gateway.usage("claude").unwrap().windows.is_empty());
    assert_eq!(ask(&gateway).await, StatusCode::OK);
}

#[tokio::test]
async fn a_grant_without_a_type_lifts_nothing_when_the_next_reading_fails() {
    // The vendor gave the week back and left the session used up, but the reading that would show it fails. Taking the
    // grant for a full reset would let requests through to extra usage.
    let grants = vec![grant("untyped", json!({"gives":"weekly","ends_at":ends_in(4)["ends_at"]}))];
    let (state, _upstream, gateway, _dir) = setup_with(grants, 80.0, 100.0).await;
    state.fail_after_spend.store(true, Ordering::SeqCst);
    gateway.tend_resets().await;
    assert_eq!(*state.claimed.lock().unwrap(), ["untyped"]);
    let reading = gateway.usage("claude").unwrap();
    assert!(reading.exhausted(Utc::now()), "{reading:?}");
    assert_eq!(ask(&gateway).await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(state.claimed.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_used_up_reading_after_a_spend_does_not_spend_a_second_grant() {
    // The usage endpoint lags and still reports the limit as used up after the first grant is spent.
    let grants = vec![grant("one", json!({"type":"full"})), grant("two", json!({"type":"full"}))];
    let (state, _upstream, gateway, _dir) = setup(grants, 100.0).await;
    state.lagging.store(true, Ordering::SeqCst);
    for _ in 0..3 {
        ask(&gateway).await;
        gateway.tend_resets().await;
    }
    assert_eq!(*state.claimed.lock().unwrap(), ["one"]);
}
