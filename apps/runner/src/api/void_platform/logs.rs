//! `void project logs`: the app's merged log tail shaped as Void log
//! entries. Tenant logs are lines, not requests, so each line becomes one
//! entry on `/` — an honest approximation the CLI renders as a tail.

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;

use crate::{
    authority::{Access, Scope},
    service, AppState,
};

use super::projects::{app_or_404, check};

#[derive(Deserialize)]
pub(crate) struct LogsQuery {
    since: Option<String>,
    limit: Option<usize>,
    #[serde(rename = "deploymentId")]
    deployment_id: Option<String>,
    level: Option<String>,
}

pub async fn logs_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Query(query): Query<LogsQuery>,
) -> impl IntoResponse {
    let app = match app_or_404(&state.pool, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Err(res) = check(&access, Scope::ProjectRead, &app.id) {
        return res;
    }
    let _ = query.since.as_deref();
    let _ = query.deployment_id.as_deref();
    let limit = query.limit.unwrap_or(200).clamp(1, 1000);
    let level = query.level.unwrap_or_else(|| "all".to_string());
    let lines = service::observe::logs_lines(&state, &app.id, None)
        .await
        .unwrap_or_default();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let needle = if level.eq_ignore_ascii_case("all") {
        None
    } else {
        Some(level.to_uppercase())
    };
    let mut entries = Vec::new();
    for line in lines.iter().rev().take(limit * 2) {
        if let Some(needle) = &needle {
            if !line.to_uppercase().contains(needle.as_str()) {
                continue;
            }
        }
        entries.push(serde_json::json!({
            "timestamp": now_ms,
            "outcome": "ok",
            "logs": [{ "level": "log", "message": [line], "timestamp": now_ms }],
            "exceptions": [],
            "url": "/",
            "method": "-",
            "status": "-",
        }));
        if entries.len() >= limit {
            break;
        }
    }
    entries.reverse();
    (StatusCode::OK, Json(serde_json::json!({ "data": entries }))).into_response()
}
