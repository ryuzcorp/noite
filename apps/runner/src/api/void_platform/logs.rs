//! `void project logs`: the app's merged log tail shaped as Void log
//! entries. Tenant logs are lines, not requests, so each line becomes one
//! entry on `/` — an honest approximation the CLI renders as a tail.
//!
//! Wire (stock `void` 1.13.1): `GET
//! /projects/:id/logs?since&limit&deploymentId&level` → `{data:
//! [{timestamp, outcome, logs: [{level, message[], timestamp}],
//! exceptions[], url, method, status}]}` (`--filter` is client-side).
//! `since` is a range (`15m`, `2h`, `3d`, default `1h`); `level` is one of
//! `error`, `warn`, `info`, `log`, `debug`, `all`.
//!
//! Per-attempt attribution comes from the target rows, not the log lines
//! (which carry no deployment id): `deploymentId` resolves to one of this
//! project's target attempts, and only timestamped lines inside its serving
//! window are returned — from the attempt's creation to its close, or to
//! now for the currently serving attempt. The live in-memory tail has no
//! timestamps, so it only joins unfiltered reads and reads for the serving
//! attempt. An unknown-but-wellformed id reads as `{data: []}`: the same
//! shape as a known attempt with no logs, so the feed is not a project
//! oracle.

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    authority::{Access, Scope},
    deployment_target, models, service, AppState,
};

use super::{
    projects::app_scoped,
    remotedb::{parse_limit, since_ms},
};

#[derive(Deserialize)]
pub(crate) struct LogsQuery {
    since: Option<String>,
    limit: Option<String>,
    #[serde(rename = "deploymentId")]
    deployment_id: Option<String>,
    level: Option<String>,
}

const LOG_LEVELS: &[&str] = &["error", "warn", "info", "log", "debug", "all"];
/// One tenant log line as a Void log entry on `/`: the CLI renders each
/// entry's `logs` block under its method/url/status line.
fn entry_for_line(line: &str, timestamp_ms: i64) -> serde_json::Value {
    json!({
        "timestamp": timestamp_ms,
        "outcome": "ok",
        "logs": [{ "level": "log", "message": [line], "timestamp": timestamp_ms }],
        "exceptions": [],
        "url": "/",
        "method": "-",
        "status": "-",
    })
}
/// What a `deploymentId` resolved to: its serving window plus whether its
/// target is a preview (and then its environment, when its storage still
/// exists). `None` reads as "no such attempt in this project" — unknown
/// renders as empty, never as an error.
struct AttemptScope {
    start_ms: i64,
    end_ms: Option<i64>,
    preview: bool,
    env: Option<models::Environment>,
}

/// Resolve a `deploymentId` to its serving window: `(start_ms, None)` for
/// the currently serving attempt (it owns everything since its creation),
/// `(start_ms, Some(end_ms))` for a closed one. Malformed ids fail closed
/// with a 400, mirroring the platform's `invalid deploymentId format`.
#[allow(clippy::result_large_err)] // Response is the natural error type for these handlers.
async fn attempt_window(
    pool: &sqlx::SqlitePool,
    app: &models::App,
    deployment_id: &str,
) -> Result<Option<AttemptScope>, axum::response::Response> {
    if uuid::Uuid::parse_str(deployment_id.trim()).is_err() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid deploymentId format"})),
        )
            .into_response());
    }
    let id = deployment_id.trim();
    let attempt = deployment_target::store::get_deployment(pool, id)
        .await
        .unwrap_or(None);
    let Some(attempt) = attempt else {
        return Ok(None);
    };
    let target = deployment_target::store::get_target(pool, &attempt.target_id)
        .await
        .unwrap_or(None);
    let Some(target) = target else {
        return Ok(None);
    };
    if target.app_id != app.id {
        return Ok(None);
    }
    let Some(start) = models::parse_time(&attempt.created_at).map(|t| t.timestamp_millis()) else {
        return Ok(None);
    };
    // A closed attempt owns its own lifetime; the serving attempt is still
    // open. Interleaved generations are rare and the window is an
    // attribution aid, not a guarantee.
    let serving: Option<(Option<String>,)> =
        sqlx::query_as("SELECT serving_deployment_id FROM deployment_target WHERE id = ?")
            .bind(&attempt.target_id)
            .fetch_optional(pool)
            .await
            .unwrap_or(None);
    // A preview attempt reads the preview's own telemetry below — never
    // production's. A preview whose storage is already gone resolves with
    // no environment, which the handler renders as empty with its marker.
    let preview = target.kind == deployment_target::TargetKind::Preview;
    let env = if preview {
        crate::db::get_environment_by_ref(pool, &app.id, &target.source_ref)
            .await
            .unwrap_or(None)
    } else {
        None
    };
    if serving.as_ref().and_then(|(sid,)| sid.as_deref()) == Some(id) {
        return Ok(Some(AttemptScope {
            start_ms: start,
            end_ms: None,
            preview,
            env,
        }));
    }
    let end = models::parse_time(&attempt.updated_at)
        .map(|t| t.timestamp_millis())
        .unwrap_or(start);
    Ok(Some(AttemptScope {
        start_ms: start,
        end_ms: Some(end),
        preview,
        env,
    }))
}

pub async fn logs_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Query(query): Query<LogsQuery>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let Some(range_ms) = since_ms(query.since.as_deref()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid since parameter, use format like 15m, 2h, 3d"})),
        )
            .into_response();
    };
    let Some(limit) = parse_limit(query.limit.as_deref(), 200) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid limit parameter, use a positive integer"})),
        )
            .into_response();
    };
    let level = query.level.as_deref().unwrap_or("all");
    if !LOG_LEVELS.contains(&level) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid level parameter, must be one of: error, warn, info, log, debug, all"})),
        )
            .into_response();
    }
    let needle = if level == "all" {
        None
    } else {
        Some(level.to_uppercase())
    };
    let matches = |line: &str| match &needle {
        Some(needle) => line.to_uppercase().contains(needle.as_str()),
        None => true,
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    let cutoff_ms = now_ms - range_ms;
    // A deployment filter narrows the read to the attempt's window; the
    // unfiltered read keeps the old merged-tail behavior with `since`
    // applied to the timestamped rows.
    let attempt = match query.deployment_id.as_deref() {
        Some(deployment_id) => match attempt_window(&state.pool, &app, deployment_id).await {
            Ok(attempt) => attempt,
            Err(res) => return res,
        },
        None => None,
    };
    if query.deployment_id.is_some() && attempt.is_none() {
        return (StatusCode::OK, Json(json!({ "data": [] }))).into_response();
    }
    // A preview attempt reads the preview's own telemetry and fleet tail —
    // never production's. A preview whose storage is already gone has no
    // rows to read: empty with its marker, like the unknown id above.
    let preview_tail_key;
    let (window_start, window_end, tail_key, target_marker) = match &attempt {
        Some(scope) => {
            let marker = if scope.preview {
                "preview"
            } else {
                "production"
            };
            let key = match scope.env.as_ref() {
                Some(env) if scope.preview => {
                    preview_tail_key =
                        crate::host::supervisor::env_fleet_key(&app.slug, &env.label);
                    preview_tail_key.as_str()
                }
                _ => &app.slug,
            };
            (
                scope.start_ms,
                scope.end_ms.unwrap_or(now_ms),
                key,
                Some(marker),
            )
        }
        None => (cutoff_ms, now_ms, app.slug.as_str(), None),
    };
    let serving = match &attempt {
        Some(scope) => scope.end_ms.is_none(),
        None => true,
    };
    let deployment = match (&query.deployment_id, target_marker) {
        (Some(id), Some(target)) => Some(json!({"id": id.trim(), "target": target})),
        _ => None,
    };
    let start_ms = window_start.max(cutoff_ms);
    let mut entries = Vec::new();
    let environment_id = attempt
        .as_ref()
        .and_then(|scope| scope.env.as_ref())
        .map(|env| env.id.clone());
    // A preview with no storage left reads nothing (but keeps its marker);
    // every other filtered read addresses its own target's telemetry.
    let readable = !matches!(&attempt, Some(scope) if scope.preview && scope.env.is_none());
    if readable {
        if let Ok(scope) =
            service::observe::telemetry_scope(&state.pool, &app.id, environment_id.as_deref()).await
        {
            let since_us = start_ms.max(0).saturating_mul(1000);
            if let Ok(rows) = crate::db::list_app_logs(
                &state.pool,
                &scope.app_id,
                &scope.environment_id,
                since_us,
                2000,
            )
            .await
            {
                for (ts_us, body) in rows {
                    let ts_ms = ts_us / 1000;
                    if ts_ms < start_ms || ts_ms > window_end {
                        continue;
                    }
                    if !matches(&body) {
                        continue;
                    }
                    entries.push((ts_ms, entry_for_line(&body, ts_ms)));
                }
            }
        }
        // The live in-memory tail has no timestamps: it joins only reads where
        // "now" belongs — the unfiltered tail and the serving attempt's.
        if serving {
            let tail = crate::host::logs::tail(&state.logs, tail_key, limit as usize * 2).await;
            for line in tail {
                if !matches(&line) {
                    continue;
                }
                entries.push((now_ms, entry_for_line(&line, now_ms)));
            }
        }
    }
    // Oldest first; the newest `limit` wins when the window overflows.
    entries.sort_by_key(|(ts, _)| *ts);
    if entries.len() > limit as usize {
        entries.drain(..entries.len() - limit as usize);
    }
    let data: Vec<serde_json::Value> = entries.into_iter().map(|(_, entry)| entry).collect();
    match deployment {
        Some(deployment) => (
            StatusCode::OK,
            Json(json!({ "data": data, "deployment": deployment })),
        )
            .into_response(),
        None => (StatusCode::OK, Json(json!({ "data": data }))).into_response(),
    }
}
