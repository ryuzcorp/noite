//! Operator build inspection: `GET /operator/v1/builds/:id` and
//! `GET /operator/v1/builds/:id/logs`.
//!
//! Noite's non-serving build ledger (`project_build`) is the backing store.
//! Upload deployments have no platform build (they return a structured 404
//! here, while a project's build list stays empty); git builds map their
//! stored bounded log tail into the Void line/seq page shape.

use std::collections::HashMap;

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::Response,
};
use chrono::DateTime;
use serde_json::{json, Value};

use super::{err_json, internal_error, ok_json, shared, OperatorAuth};
use crate::AppState;

fn build_not_found() -> Response {
    err_json(StatusCode::NOT_FOUND, "operator_error", "Build not found.")
}

fn build_ts_ms(row: &shared::BuildRecord) -> i64 {
    [
        row.finished_at.as_deref(),
        Some(row.updated_at.as_str()),
        row.started_at.as_deref(),
        Some(row.created_at.as_str()),
    ]
    .into_iter()
    .flatten()
    .find_map(|raw| {
        DateTime::parse_from_rfc3339(raw)
            .ok()
            .map(|dt| dt.timestamp_millis())
    })
    .unwrap_or(0)
}

/// `GET /operator/v1/builds/:id`
pub(super) async fn get_build(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
) -> Response {
    let result = async {
        let Some(row) = shared::load_build(&state.pool, &id).await? else {
            return Ok::<Response, sqlx::Error>(build_not_found());
        };
        let owner: Option<String> = sqlx::query_scalar("SELECT user_id FROM app WHERE id = ?")
            .bind(&row.project_id)
            .fetch_optional(&state.pool)
            .await?;
        let terminal = shared::build_is_terminal(&row.status);
        Ok(ok_json(json!({
            "build": shared::build_json(&row, owner.as_deref()),
            "terminal": terminal,
        })))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator build read failed");
        internal_error()
    })
}

/// `GET /operator/v1/builds/:id/logs?since=&limit=`
pub(super) async fn build_logs(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let since = match query.get("since") {
        None => 0_i64,
        Some(raw) => match raw.parse::<i64>() {
            Ok(value) if value >= 0 => value,
            _ => {
                return err_json(
                    StatusCode::BAD_REQUEST,
                    "operator_error",
                    "since must be a nonnegative integer cursor.",
                )
            }
        },
    };
    let limit = match query.get("limit") {
        None => 500_i64,
        Some(raw) => match raw.parse::<i64>() {
            Ok(value) if (1..=500).contains(&value) => value,
            _ => {
                return err_json(
                    StatusCode::BAD_REQUEST,
                    "operator_error",
                    "limit must be between 1 and 500.",
                )
            }
        },
    };
    let result = async {
        let Some(row) = shared::load_build(&state.pool, &id).await? else {
            return Ok::<Response, sqlx::Error>(build_not_found());
        };
        let ts = build_ts_ms(&row);
        let all_lines: Vec<&str> = row.log.lines().collect();
        let start = if since <= 0 {
            0
        } else {
            (since as usize).min(all_lines.len())
        };
        let remaining = &all_lines[start.min(all_lines.len())..];
        let page_len = limit as usize;
        let has_more = remaining.len() > page_len;
        let mut lines = Vec::new();
        let mut last_seq = since;
        for (offset, line) in remaining.iter().take(page_len).enumerate() {
            let seq = (start + offset + 1) as i64;
            last_seq = seq;
            lines.push(json!({
                "seq": seq,
                "line": line,
                "stream": "stdout",
                "ts": ts,
            }));
        }
        let terminal = shared::build_is_terminal(&row.status);
        let status = shared::build_status_word(&row.status);
        Ok(ok_json(json!({
            "lines": lines,
            "lastSeq": last_seq,
            "hasMore": has_more,
            "status": status,
            "terminal": terminal,
            "logsComplete": terminal,
            "external": Value::Null,
        })))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator build logs failed");
        internal_error()
    })
}
