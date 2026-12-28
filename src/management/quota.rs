use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State, rejection::QueryRejection};
use axum::http::StatusCode;
use serde::Deserialize;

use super::{ApiError, ApiResult};
use crate::Gateway;
use crate::observability::Database;
use crate::providers::Kind;
use crate::quota::{Account, History, Period, Sample};

#[derive(Deserialize)]
pub(super) struct HistoryQuery {
    window: Option<String>,
    hours: Option<u32>,
    from: Option<i64>,
}

pub(super) async fn history(
    State(gateway): State<Arc<Gateway>>,
    query: Result<Query<HistoryQuery>, QueryRejection>,
) -> ApiResult<Json<History>> {
    let invalid = || ApiError(StatusCode::BAD_REQUEST, "Invalid quota history query".into());
    let Query(query) = query.map_err(|_| invalid())?;
    let period = match query.window.as_deref().unwrap_or("week") {
        "week" => Period::Week,
        "session" => Period::Session,
        _ => return Err(invalid()),
    };
    let hours = query.hours.unwrap_or(24);
    if !matches!(hours, 1 | 3 | 6 | 24) {
        return Err(invalid());
    }
    let config = gateway.config();
    let accounts = gateway
        .accounts()
        .into_iter()
        .filter(|account| account.provider.kind() == Kind::Subscription && !config.account(&account.id).disabled)
        .map(|account| {
            let provider = account.provider.id();
            Account {
                current: gateway.usage(&account.id).and_then(|usage| Sample::from_usage(&account.id, provider, &usage)),
                weight: config.account(&account.id).weight,
                id: account.id.clone(),
                name: account.identity().0.unwrap_or_else(|| account.id.clone()),
                provider: provider.into(),
                label: account.provider.label().into(),
            }
        })
        .collect::<Vec<_>>();
    let now = chrono::Utc::now().timestamp_millis();
    let from = query.from.unwrap_or(now - crate::quota::HISTORY).clamp(0, now);
    let path = gateway.settings.logs.as_ref().map(|logs| logs.path().to_path_buf());
    let available = path.is_some();
    let history = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let (samples, earliest) = match path {
            Some(path) => {
                let database = Database::open(&path)?;
                // Burn rates read the last day even when the requested range starts later.
                let since = from.min(now - crate::quota::LONGEST_BURN) - 20 * 60_000;
                (database.quota_samples(since)?, database.earliest_quota_sample()?)
            }
            None => (Vec::new(), None),
        };
        let mut history = crate::quota::history(&accounts, &samples, period, hours, from, now);
        history.available = available;
        history.earliest = earliest;
        Ok(history)
    })
    .await??;
    Ok(Json(history))
}
