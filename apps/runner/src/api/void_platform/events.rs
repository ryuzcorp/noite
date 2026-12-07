//! Deploy event stream: appended by the deploy task, streamed live by the
//! deploy POST, paged by the CLI's observation poll.
//!
//! One row per `(deployment_id, seq)`, 1-based, matching the CLI's strict
//! sequence validation (ordered, no gaps, `lastSeq` high-water mark).

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    authority::{Access, Scope},
    models::now_iso,
    AppState,
};

use super::{err, projects::check};
use crate::api::void_platform::projects::app_or_404;

/// Append one event; returns its 1-based seq.
pub async fn append(
    pool: &sqlx::SqlitePool,
    deployment_id: &str,
    event: &Value,
) -> Result<i64, sqlx::Error> {
    let row: (i64,) = sqlx::query_as(
        "SELECT COALESCE(MAX(seq), 0) + 1 FROM void_deploy_event WHERE deployment_id = ?",
    )
    .bind(deployment_id)
    .fetch_one(pool)
    .await?;
    sqlx::query("INSERT INTO void_deploy_event (deployment_id, seq, event_json) VALUES (?, ?, ?)")
        .bind(deployment_id)
        .bind(row.0)
        .bind(event.to_string())
        .execute(pool)
        .await?;
    Ok(row.0)
}

#[derive(Deserialize)]
pub(crate) struct PollQuery {
    since: Option<i64>,
}

/// `GET .../deployments/:id/events?since=N`: the CLI's observation pages.
pub async fn poll_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, deployment_id)): Path<(String, String)>,
    Query(query): Query<PollQuery>,
) -> impl IntoResponse {
    let app = match app_or_404(&state.pool, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Err(res) = check(&access, Scope::ProjectRead, &app.id) {
        return res;
    }
    // Ownership first: a deployment of another project reads as not found.
    let target: Option<(String,)> =
        sqlx::query_as("SELECT target_id FROM target_deployment WHERE id = ?")
            .bind(deployment_id.trim())
            .fetch_optional(&state.pool)
            .await
            .unwrap_or(None);
    let Some((target_id,)) = target else {
        return err(
            StatusCode::NOT_FOUND,
            "not_found",
            "deployment not found".into(),
        );
    };
    let owner: Option<(String,)> =
        sqlx::query_as("SELECT app_id FROM deployment_target WHERE id = ?")
            .bind(&target_id)
            .fetch_optional(&state.pool)
            .await
            .unwrap_or(None);
    if owner.map(|(app_id,)| app_id) != Some(app.id.clone()) {
        return err(
            StatusCode::NOT_FOUND,
            "not_found",
            "deployment not found".into(),
        );
    }
    let since = query.since.unwrap_or(0).max(0);
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT seq, event_json FROM void_deploy_event \
         WHERE deployment_id = ? AND seq > ? ORDER BY seq ASC LIMIT 1000",
    )
    .bind(deployment_id.trim())
    .bind(since)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    let last: Option<(i64,)> = sqlx::query_as(
        "SELECT COALESCE(MAX(seq), 0) FROM void_deploy_event WHERE deployment_id = ?",
    )
    .bind(deployment_id.trim())
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    let last_seq = last.map(|(n,)| n).unwrap_or(0);
    // Terminal when the target row closed: the CLI stops polling on the
    // terminal flag, and a finished deploy's events never change.
    let status: Option<(String,)> =
        sqlx::query_as("SELECT status FROM target_deployment WHERE id = ?")
            .bind(deployment_id.trim())
            .fetch_optional(&state.pool)
            .await
            .unwrap_or(None);
    let terminal = matches!(
        status.map(|(s,)| s).as_deref(),
        Some("serving") | Some("failed") | Some("cancelled") | Some("stopped") | Some("superseded")
    );
    let events: Vec<Value> = rows
        .into_iter()
        .map(|(seq, event_json)| {
            let event: Value = serde_json::from_str(&event_json).unwrap_or(Value::Null);
            json!({ "seq": seq, "event": event })
        })
        .collect();
    (
        StatusCode::OK,
        Json(json!({
            "deploymentId": deployment_id.trim(),
            "events": events,
            "lastSeq": last_seq,
            "terminal": terminal,
        })),
    )
        .into_response()
}

/// The current high-water mark (for the live POST stream's resume).
pub async fn last_seq(pool: &sqlx::SqlitePool, deployment_id: &str) -> i64 {
    sqlx::query_as::<_, (i64,)>(
        "SELECT COALESCE(MAX(seq), 0) FROM void_deploy_event WHERE deployment_id = ?",
    )
    .bind(deployment_id)
    .fetch_optional(pool)
    .await
    .unwrap_or(None)
    .map(|(n,)| n)
    .unwrap_or(0)
}

#[allow(dead_code)]
pub fn _now() -> String {
    now_iso()
}
