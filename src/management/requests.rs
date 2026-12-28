use std::collections::HashSet;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path, Query, State, rejection::JsonRejection, rejection::QueryRejection};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::Gateway;
use crate::management::{ApiError, ApiResult};
use crate::observability::{Database, RequestCursor, RequestDetail, RequestFilter, RequestSummary, device_names};

const DEVICE_CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Deserialize)]
pub(super) struct RequestsQuery {
    limit: Option<String>,
    before: Option<String>,
    after: Option<String>,
    search: Option<String>,
    status: Option<String>,
}

impl RequestsQuery {
    fn filter(self) -> ApiResult<RequestFilter> {
        let invalid = || ApiError(StatusCode::BAD_REQUEST, "Invalid request query".into());
        let limit = self.limit.map(|value| value.parse::<usize>().map_err(|_| invalid())).transpose()?.unwrap_or(50);
        if !(1..=100).contains(&limit) || (self.before.is_some() && self.after.is_some()) {
            return Err(invalid());
        }
        let before = self.before.map(|value| parse_cursor(&value).ok_or_else(invalid)).transpose()?;
        let after = self.after.map(|value| parse_cursor(&value).ok_or_else(invalid)).transpose()?;
        let search = self.search.map(|search| search.trim().to_owned()).filter(|search| !search.is_empty());
        if search.as_ref().is_some_and(|search| search.len() > 256) {
            return Err(invalid());
        }
        let failed = match self.status.as_deref() {
            None => false,
            Some("failed") => true,
            Some(_) => return Err(invalid()),
        };
        Ok(RequestFilter { before, after, search, failed, limit })
    }
}

fn parse_cursor(value: &str) -> Option<RequestCursor> {
    let (started_at, id) = value.split_once(':')?;
    if id.contains(':') {
        return None;
    }
    if started_at.is_empty() || !started_at.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let started_at = started_at.parse::<i64>().ok().filter(|value| *value >= 0)?;
    let id = uuid::Uuid::parse_str(id).ok()?.to_string();
    Some(RequestCursor { started_at, id })
}

#[derive(Deserialize)]
pub(super) struct Updates {
    ids: Vec<String>,
}

pub(super) async fn list(
    State(gateway): State<std::sync::Arc<Gateway>>,
    query: Result<Query<RequestsQuery>, QueryRejection>,
) -> ApiResult<Json<Value>> {
    let Query(query) = query.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "Invalid request query".into()))?;
    let filter = query.filter()?;
    let path = gateway.settings.logs.as_ref().map(|logs| logs.path().to_path_buf());
    let available = path.is_some();
    let page = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let Some(path) = path else {
            return Ok(crate::observability::RequestPage { requests: Vec::new(), has_older: false, has_more: false });
        };
        Ok(Database::open(&path)?.request_page(&filter)?)
    })
    .await??;
    let requests = resolve_devices(&gateway, page.requests).await;
    Ok(Json(json!({"available":available,"requests":requests,"has_older":page.has_older,"has_more":page.has_more})))
}

pub(super) async fn updates(
    State(gateway): State<std::sync::Arc<Gateway>>,
    input: Result<Json<Updates>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(input) = input.map_err(|_| ApiError(StatusCode::BAD_REQUEST, "Invalid request update body".into()))?;
    if input.ids.len() > 500 {
        return Err(ApiError(StatusCode::BAD_REQUEST, "Invalid request update IDs".into()));
    }
    let parsed = input.ids.iter().map(|id| uuid::Uuid::parse_str(id)).collect::<Result<Vec<_>, _>>();
    let Ok(parsed) = parsed else {
        return Err(ApiError(StatusCode::BAD_REQUEST, "Invalid request update IDs".into()));
    };
    let mut unique = HashSet::with_capacity(parsed.len());
    if parsed.iter().any(|id| !unique.insert(*id)) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "Invalid request update IDs".into()));
    }
    let ids = parsed.into_iter().map(|id| id.to_string()).collect::<Vec<_>>();
    let path = gateway.settings.logs.as_ref().map(|logs| logs.path().to_path_buf());
    let available = path.is_some();
    let requests = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let Some(path) = path else { return Ok(Vec::new()) };
        Ok(Database::open(&path)?.request_updates(&ids)?)
    })
    .await??;
    let requests = resolve_devices(&gateway, requests).await;
    Ok(Json(json!({"available":available,"requests":requests})))
}

pub(super) async fn detail(
    State(gateway): State<std::sync::Arc<Gateway>>,
    Path(id): Path<String>,
) -> ApiResult<Json<RequestDetail>> {
    let id = uuid::Uuid::parse_str(&id)
        .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "Invalid request ID".into()))?
        .to_string();
    let path = gateway.settings.logs.as_ref().map(|logs| logs.path().to_path_buf());
    let mut detail = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let missing = || ApiError(StatusCode::NOT_FOUND, "Request not found".into());
        let path = path.ok_or_else(missing)?;
        Database::open(&path)?.request_detail(&id)?.ok_or_else(missing)
    })
    .await??;
    detail.request = resolve_devices(&gateway, vec![detail.request]).await.remove(0);
    Ok(Json(detail))
}

async fn resolve_devices(gateway: &Gateway, mut requests: Vec<RequestSummary>) -> Vec<RequestSummary> {
    let now = Instant::now();
    let ips = requests.iter().filter_map(|request| request.client_ip.clone()).collect::<HashSet<_>>();
    let missing = {
        let mut cache = gateway.admin.device_names.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.retain(|_, (expires, _)| *expires > now);
        ips.iter().filter(|ip| !cache.contains_key(*ip)).cloned().collect::<Vec<_>>()
    };
    if !missing.is_empty() {
        let resolved = device_names(missing.iter().map(String::as_str)).await;
        let mut cache = gateway.admin.device_names.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let expires = Instant::now() + DEVICE_CACHE_TTL;
        for ip in missing {
            cache.insert(ip.clone(), (expires, resolved.get(&ip).cloned()));
        }
        if cache.len() > super::DEVICE_CACHE_LIMIT {
            let mut oldest = cache.iter().map(|(ip, (expires, _))| (ip.clone(), *expires)).collect::<Vec<_>>();
            oldest.sort_by_key(|(_, expires)| *expires);
            for (ip, _) in oldest.into_iter().take(cache.len() - super::DEVICE_CACHE_LIMIT) {
                cache.remove(&ip);
            }
        }
    }
    let cache = gateway.admin.device_names.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for request in &mut requests {
        request.device = request.client_ip.as_ref().and_then(|ip| cache.get(ip)).and_then(|(_, name)| name.clone());
    }
    requests
}
