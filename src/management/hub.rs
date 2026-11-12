//! Read-only CLIProxyAPI management compatibility for external quota readers.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, State, rejection::JsonRejection};
use axum::http::{HeaderValue, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, ApiResult};
use crate::Gateway;
use crate::usage::QuotaSource;

const CLAUDE_USAGE: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX_USAGE: &str = "https://chatgpt.com/backend-api/wham/usage";
const CODEX_CREDITS: &str = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";

pub(crate) fn router(gateway: &Arc<Gateway>) -> Router<Arc<Gateway>> {
    Router::new()
        .route("/v0/management/auth-files", get(auth_files))
        .route("/v0/management/api-call", post(api_call))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .route_layer(middleware::from_fn_with_state(gateway.clone(), authorize))
}

async fn authorize(State(gateway): State<Arc<Gateway>>, request: Request<Body>, next: Next) -> Response {
    let bearer = request
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("Bearer "));
    let mut response = if bearer && crate::gateway::client_name(&gateway.config(), request.headers()).is_some() {
        next.run(request).await
    } else {
        let mut response =
            ApiError(StatusCode::UNAUTHORIZED, "Invalid or missing client API key".into()).into_response();
        response.headers_mut().insert("www-authenticate", HeaderValue::from_static("Bearer"));
        response
    };
    response.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    response.headers_mut().insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    response
}

async fn auth_files(State(gateway): State<Arc<Gateway>>) -> Json<Value> {
    let config = gateway.config();
    // Reference: CLIProxyAPI ListAuthFiles and T3 cliproxyApi.ts AuthFile.
    // Only display identity is returned; id_token is metadata, never the credential's JWT.
    let files = gateway
        .accounts()
        .into_iter()
        .filter_map(|account| {
            let source = account.provider.quota_source()?;
            let (email, account_id) = account.identity();
            let mut file = json!({
                "id":account.id,"auth_index":account.id,
                "provider":match source { QuotaSource::Claude => "claude", QuotaSource::Codex => "codex" },
                "disabled":config.account(&account.id).disabled,
            });
            if let Some(email) = email {
                file["email"] = email.into();
            }
            if source == QuotaSource::Codex
                && let Some(id) = account_id
            {
                file["id_token"] = json!({"chatgpt_account_id":id});
            }
            Some(file)
        })
        .collect::<Vec<_>>();
    Json(json!({"files":files}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiCall {
    auth_index: String,
    method: String,
    url: String,
    // The provider builds its own headers. Caller-supplied headers never reach an upstream.
    #[serde(default, rename = "header")]
    _header: HashMap<String, String>,
    #[serde(default)]
    data: Option<String>,
}

async fn api_call(
    State(gateway): State<Arc<Gateway>>,
    request: Result<Json<ApiCall>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(request) = request.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "Invalid management request".into()))?;
    if !request.method.eq_ignore_ascii_case("GET") || request.data.as_deref().is_some_and(|data| !data.is_empty()) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "Only quota reads are supported".into()));
    }
    let source = match request.url.as_str() {
        CLAUDE_USAGE => QuotaSource::Claude,
        CODEX_USAGE | CODEX_CREDITS => QuotaSource::Codex,
        _ => return Err(ApiError(StatusCode::BAD_REQUEST, "Unsupported quota URL".into())),
    };
    let account = gateway
        .accounts()
        .into_iter()
        .find(|account| account.id == request.auth_index)
        .ok_or_else(|| ApiError(StatusCode::BAD_REQUEST, "Unknown auth_index".into()))?;
    if gateway.config().account(&account.id).disabled {
        return Err(ApiError(StatusCode::FORBIDDEN, "Account is disabled".into()));
    }
    if account.provider.quota_source() != Some(source) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "Quota URL does not match this account".into()));
    }
    // Reference: CLIProxyAPI APICall's status_code/header/body wrapper.
    // Deliberate restriction: allowlisted reads use the provider's shared quota cache, not an arbitrary HTTP relay.
    let report = match gateway.quota_report(&account).await {
        Ok(report) => report,
        Err(error) => return Ok(wrapped(error.status(), json!({"error":"Account quota is unavailable"}))),
    };
    let body = if request.url == CODEX_CREDITS {
        match report.credits {
            Some(credits) => credits,
            None if report.usage["rate_limit_reset_credits"]["available_count"].as_u64() == Some(0) => {
                json!({"credits":[]})
            }
            None => return Ok(wrapped(503, json!({"error":"Reset credit information is unavailable"}))),
        }
    } else {
        report.usage
    };
    Ok(wrapped(200, body))
}

fn wrapped(status: u16, body: Value) -> Json<Value> {
    Json(json!({"status_code":status,"header":{},"body":body.to_string()}))
}
