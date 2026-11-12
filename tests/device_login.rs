mod common;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Form, Json, Router};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use proxi::auth::oauth::{self, DeviceConfig};
use proxi::providers::{OpenAiOAuth, Provider};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[derive(Clone, Default)]
struct StateData {
    polls: Arc<AtomicUsize>,
    exchanges: Arc<tokio::sync::Mutex<Vec<std::collections::BTreeMap<String, String>>>>,
}
async fn poll(State(state): State<StateData>, Json(body): Json<Value>) -> Response {
    assert_eq!(body["device_auth_id"], "device-id");
    assert_eq!(body["user_code"], "ABCD");
    if state.polls.fetch_add(1, Ordering::SeqCst) == 0 {
        return StatusCode::FORBIDDEN.into_response();
    }
    let verifier = "device-code-verifier";
    Json(json!({"authorization_code":"authorization-code","code_verifier":verifier,"code_challenge":URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))})).into_response()
}

#[tokio::test]
async fn device_login_polls_then_exchanges_with_the_device_redirect_uri() {
    let state = StateData::default();
    let app=Router::new().route("/usercode",post(|Json(body):Json<Value>|async move {
        assert_eq!(body["client_id"],"app_EMoamEEZ73f0CkXaXp7hrann");Json(json!({"device_auth_id":"device-id","usercode":"ABCD","interval":"1"}))
    })).route("/poll",post(poll)).route("/token",post(|State(state):State<StateData>,Form(body):Form<std::collections::BTreeMap<String,String>>|async move {
        state.exchanges.lock().await.push(body);Json(json!({"access_token":"access","refresh_token":"refresh","expires_in":3600}))
    })).with_state(state.clone());
    let server = common::serve(app).await;
    let base = server.url.clone();
    let provider = OpenAiOAuth::with_endpoints(&base, format!("{base}/token"));
    let config = provider.oauth().unwrap();
    let device = DeviceConfig {
        user_code_url: format!("{base}/usercode"),
        poll_url: format!("{base}/poll"),
        verification_url: "https://example.invalid/device".into(),
        redirect_uri: "https://auth.openai.com/deviceauth/callback",
    };
    let client = proxi::gateway::http_client().unwrap();
    let challenge = oauth::start_device(&client, &config, &device).await.unwrap();
    assert_eq!(challenge.user_code, "ABCD");
    assert!(!format!("{challenge:?}").contains("device-id"));
    let credentials = oauth::finish_device(&client, &config, &device, challenge).await.unwrap();
    assert_eq!(credentials.access_token.expose(), "access");
    assert_eq!(credentials.refresh_token.unwrap().expose(), "refresh");
    let exchanges = state.exchanges.lock().await;
    assert_eq!(exchanges.len(), 1);
    assert_eq!(exchanges[0]["redirect_uri"], device.redirect_uri);
    assert_eq!(exchanges[0]["code_verifier"], "device-code-verifier");
}
