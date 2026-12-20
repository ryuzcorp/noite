//! Operator deployment administration: list/show/cancel/logs (plus the
//! structured N/A refusal for legacy asset migration).
//!
//! Noite's deployment history is the unified target ledger
//! (`deployment_target` + `target_deployment`, stack spec §3.2), joined with
//! `void_deployment_meta` for uploads. Status words are translated to the
//! Void CLI's vocabulary (`queued` → `pending`, `building|checking|staging`
//! → `uploading`, `activating` → `prerendering`, `serving|superseded` →
//! `live`, `cancelled|stopped` → `canceled`). Runtime logs come from the
//! app's own log ring/window scoped to the deployment attempt (Noite logs
//! carry no Void deployment id, so the attempt lifetime is the attribution
//! window), with the upstream cursor/watermark follow protocol.

use std::collections::HashMap;

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::Response,
};
use base64::Engine;
use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::{json, Value};

use crate::deployment_target::TargetDeployStatus;
use crate::AppState;

use super::{
    authority_audit, dry_run, err_json, internal_error, invalid_argument, ok_json, page_fields,
    pagination, preview, shared, OperatorAuth, OperatorBody,
};

const DEPLOYMENT_STATUSES: &[&str] = &[
    "pending",
    "uploading",
    "migrating",
    "prerendering",
    "canceling",
    "cutover",
    "compensating",
    "live",
    "failed",
    "canceled",
];
const FOLLOW_OVERLAP_MS: i64 = 5 * 60 * 1000;

fn deployment_not_found() -> Response {
    err_json(
        StatusCode::NOT_FOUND,
        "operator_error",
        "Deployment not found.",
    )
}

fn validation_error(message: &str) -> Response {
    err_json(StatusCode::BAD_REQUEST, "operator_error", message)
}

/// `GET /operator/v1/deployments?project=&status=&search=&page=&limit=`
pub(super) async fn list_deployments(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let page = match pagination(&query) {
        Ok(page) => page,
        Err(response) => return response,
    };
    let project = query
        .get("project")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let status = query
        .get("status")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if let Some(status) = &status {
        if !DEPLOYMENT_STATUSES.contains(&status.as_str()) {
            return validation_error("Unknown deployment status.");
        }
    }
    let search = query
        .get("search")
        .map(|value| value.to_string())
        .filter(|value| !value.is_empty());
    let result = async {
        let mut conditions: Vec<String> = Vec::new();
        let mut binds: Vec<String> = Vec::new();
        if let Some(project) = &project {
            conditions.push("(a.id = ? OR a.slug = ?)".to_string());
            binds.push(project.clone());
            binds.push(project.clone());
        }
        if let Some(status) = &status {
            let raw = shared::target_status_from_word(status);
            if raw.is_empty() {
                conditions.push("1 = 0".to_string());
            } else {
                let marks = raw.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                conditions.push(format!("d.status IN ({marks})"));
                for value in raw {
                    binds.push((*value).to_string());
                }
            }
        }
        if let Some(needle) = &search {
            let pattern = format!("%{needle}%");
            conditions.push(
                "(LOWER(d.id) LIKE LOWER(?) OR LOWER(a.slug) LIKE LOWER(?) \
                 OR LOWER(d.status) LIKE LOWER(?) OR LOWER(d.sha) LIKE LOWER(?) \
                 OR LOWER(d.intent) LIKE LOWER(?) OR LOWER(COALESCE(m.client_sha, '')) LIKE LOWER(?))"
                    .to_string(),
            );
            for _ in 0..6 {
                binds.push(pattern.clone());
            }
        }
        let where_sql = if conditions.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conditions.join(" AND "))
        };
        let select_sql = format!(
            "{} {} ORDER BY d.created_at DESC, d.id DESC LIMIT ? OFFSET ?",
            shared::DEPLOYMENT_SELECT, where_sql
        );
        let mut q = sqlx::query_as::<_, shared::DeploymentRecord>(sqlx::AssertSqlSafe(select_sql));
        for value in &binds {
            q = q.bind(value);
        }
        let rows = q
            .bind(page.limit as i64)
            .bind(page.offset as i64)
            .fetch_all(&state.pool)
            .await?;
        let count_sql = format!(
            "SELECT COUNT(*) FROM target_deployment d \
             JOIN deployment_target t ON t.id = d.target_id \
             JOIN app a ON a.id = t.app_id \
             LEFT JOIN void_deployment_meta m ON m.deployment_id = d.id{}",
            if where_sql.is_empty() {
                String::new()
            } else {
                where_sql.clone()
            }
        );
        let mut q = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(count_sql));
        for value in &binds {
            q = q.bind(value);
        }
        let total = q.fetch_one(&state.pool).await?;
        let deployments: Vec<Value> = rows
            .iter()
            .map(|row| shared::deployment_json(row, true))
            .collect();
        let mut out = page_fields(page, total);
        if let Some(obj) = out.as_object_mut() {
            obj.insert("deployments".to_string(), Value::Array(deployments));
        }
        Ok::<Response, sqlx::Error>(ok_json(out))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator deployment list failed");
        internal_error()
    })
}

/// `GET /operator/v1/deployments/:id`
pub(super) async fn get_deployment(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
) -> Response {
    let result = async {
        let Some(record) = shared::load_deployment(&state.pool, &id).await? else {
            return Ok::<Response, sqlx::Error>(deployment_not_found());
        };
        let project = match crate::db::get_app(&state.pool, &record.app_id).await? {
            Some(app) => {
                let mut values =
                    shared::project_values(&state.pool, std::slice::from_ref(&app)).await?;
                values.pop().unwrap_or(Value::Null)
            }
            None => Value::Null,
        };
        Ok(ok_json(json!({
            "deployment": shared::deployment_json(&record, false),
            "project": project,
        })))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator deployment read failed");
        internal_error()
    })
}

/// `POST /operator/v1/deployments/:id/cancel {}`
pub(super) async fn cancel_deployment(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    let is_dry = dry_run(&body.0);
    let result = async {
        let Some(record) = shared::load_deployment(&state.pool, &id).await? else {
            return Ok::<Response, sqlx::Error>(deployment_not_found());
        };
        let status = shared::parse_target_status(&record.status);
        let stoppable = matches!(
            status,
            Some(
                TargetDeployStatus::Queued
                    | TargetDeployStatus::Building
                    | TargetDeployStatus::Checking
                    | TargetDeployStatus::Staging
            )
        );
        if !stoppable {
            return Ok(err_json(
                StatusCode::CONFLICT,
                "operator_error",
                format!(
                    "Deployment cannot be canceled while {}.",
                    shared::deployment_status_word_str(&record.status)
                ),
            ));
        }
        if is_dry {
            return Ok(ok_json(preview(
                "deployment.cancel",
                Value::String(record.id.clone()),
                json!({ "deployment": shared::deployment_json(&record, false) }),
            )));
        }
        let Some(row) = crate::deployment_target::get_deployment(&state.pool, &record.id).await?
        else {
            return Ok(deployment_not_found());
        };
        let trip = crate::deploy::cancel::CANCELS.cancel(&row.id);
        if matches!(trip, crate::deploy::cancel::CancelOutcome::Committed) {
            authority_audit(
                &state.pool,
                &auth,
                "operator.deployment.cancel",
                Some(&record.app_id),
                Some(&record.target_id),
                Some(&record.sha),
                "refused",
            )
            .await;
            return Ok(err_json(
                StatusCode::CONFLICT,
                "operator_error",
                format!(
                    "Deployment cannot be canceled while {}.",
                    shared::deployment_status_word(row.status)
                ),
            ));
        }
        let tripped = matches!(trip, crate::deploy::cancel::CancelOutcome::Signalled);
        match crate::deployment_target::transition(
            &state.pool,
            &row.target_id,
            &row.id,
            row.generation,
            TargetDeployStatus::Cancelled,
            Some("Deployment was canceled"),
        )
        .await
        {
            Ok(crate::deployment_target::TransitionOutcome::Applied) => {
                authority_audit(
                    &state.pool,
                    &auth,
                    "operator.deployment.cancel",
                    Some(&record.app_id),
                    Some(&record.target_id),
                    Some(&record.sha),
                    "ok",
                )
                .await;
                let updated = shared::load_deployment(&state.pool, &record.id)
                    .await?
                    .unwrap_or(record);
                Ok(ok_json(json!({
                    "deployment": shared::deployment_json(&updated, false),
                })))
            }
            Ok(crate::deployment_target::TransitionOutcome::RefusedStale { .. }) if tripped => {
                match crate::deployment_target::force_cancel_attempt(
                    &state.pool,
                    &row.id,
                    "Deployment was canceled",
                )
                .await
                {
                    Ok(true) => {
                        authority_audit(
                            &state.pool,
                            &auth,
                            "operator.deployment.cancel",
                            Some(&record.app_id),
                            Some(&record.target_id),
                            Some(&record.sha),
                            "ok",
                        )
                        .await;
                        let updated = shared::load_deployment(&state.pool, &record.id)
                            .await?
                            .unwrap_or(record);
                        Ok(ok_json(json!({
                            "deployment": shared::deployment_json(&updated, false),
                        })))
                    }
                    _ => {
                        authority_audit(
                            &state.pool,
                            &auth,
                            "operator.deployment.cancel",
                            Some(&record.app_id),
                            Some(&record.target_id),
                            Some(&record.sha),
                            "refused",
                        )
                        .await;
                        Ok(err_json(
                            StatusCode::CONFLICT,
                            "operator_error",
                            format!(
                                "Deployment cannot be canceled while {}.",
                                shared::deployment_status_word_str(&record.status)
                            ),
                        ))
                    }
                }
            }
            Ok(_) => {
                authority_audit(
                    &state.pool,
                    &auth,
                    "operator.deployment.cancel",
                    Some(&record.app_id),
                    Some(&record.target_id),
                    Some(&record.sha),
                    "refused",
                )
                .await;
                let current = shared::load_deployment(&state.pool, &record.id)
                    .await?
                    .map(|row| shared::deployment_status_word_str(&row.status).to_string())
                    .unwrap_or_else(|| "canceled".to_string());
                Ok(err_json(
                    StatusCode::CONFLICT,
                    "operator_error",
                    format!("Deployment cannot be canceled while {current}."),
                ))
            }
            Err(error) => {
                tracing::error!(error = %error, "operator deployment cancel transition failed");
                Err(error)
            }
        }
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator deployment cancel failed");
        internal_error()
    })
}

/// `POST /operator/v1/deployments/:id/migrate-assets {cursor?}`: legacy R2
/// asset migration is Cloudflare-hosted-runtime specific; Noite's uploaded
/// assets live in its own content-addressed store. Refuse before any preview.
pub(super) async fn migrate_assets(
    State(_state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Path(_id): Path<String>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    if let Some(cursor) = body.0.get("cursor") {
        if !cursor.is_string() {
            return invalid_argument("cursor must be a string.");
        }
    }
    err_json(
        StatusCode::NOT_IMPLEMENTED,
        "capability_unavailable",
        "Noite stores uploaded deployment assets in its own content-addressed store; there is no legacy Cloudflare R2 asset layout to migrate.",
    )
}

fn parse_since_ms(value: &str) -> Result<i64, ()> {
    let trimmed = value.trim();
    let now = Utc::now().timestamp_millis();
    let (num, unit) = trimmed.split_at(trimmed.len().saturating_sub(1));
    let multiplier = match unit {
        "m" => Some(60_000_i64),
        "h" => Some(3_600_000_i64),
        "d" => Some(86_400_000_i64),
        _ => None,
    };
    let duration = match multiplier {
        Some(multiplier) if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) => {
            let amount = num.parse::<i64>().map_err(|_| ())?;
            Some(now - amount.checked_mul(multiplier).ok_or(())?)
        }
        _ => None,
    };
    let parsed = if let Some(parsed) = duration {
        parsed
    } else if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        trimmed.parse::<i64>().map_err(|_| ())?
    } else if let Ok(datetime) = DateTime::parse_from_rfc3339(trimmed) {
        datetime.timestamp_millis()
    } else if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        naive.and_utc().timestamp_millis()
    } else if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S") {
        naive.and_utc().timestamp_millis()
    } else {
        return Err(());
    };
    if !(0..=8_640_000_000_000_000).contains(&parsed) {
        return Err(());
    }
    Ok(parsed)
}

fn parse_follow_after(value: &str) -> Result<i64, ()> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    let parsed = value.parse::<i64>().map_err(|_| ())?;
    if parsed < 0 || parsed > Utc::now().timestamp_millis() {
        return Err(());
    }
    Ok(parsed)
}

fn encode_cursor(payload: &Value) -> String {
    base64::engine::general_purpose::STANDARD.encode(payload.to_string())
}

fn decode_cursor(
    cursor: &str,
    deployment_id: &str,
    clock: &str,
    now_ms: i64,
) -> Result<(i64, i64, usize), ()> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(cursor)
        .map_err(|_| ())?;
    let parsed: Value = serde_json::from_slice(&bytes).map_err(|_| ())?;
    let obj = parsed.as_object().ok_or(())?;
    if obj.get("id").and_then(Value::as_str) != Some(deployment_id)
        || obj.get("clock").and_then(Value::as_str) != Some(clock)
    {
        return Err(());
    }
    let since = obj
        .get("since")
        .and_then(Value::as_i64)
        .filter(|value| *value >= 0)
        .ok_or(())?;
    let until = obj
        .get("until")
        .and_then(Value::as_i64)
        .filter(|value| *value >= 0)
        .ok_or(())?;
    let offset = obj
        .get("offset")
        .and_then(Value::as_i64)
        .filter(|value| *value >= 0 && *value <= 1_000_000)
        .ok_or(())?;
    if since > until || until > now_ms {
        return Err(());
    }
    Ok((since, until, offset as usize))
}

fn log_row(ts_ms: i64, body: &str) -> Value {
    json!({
        "timestamp": ts_ms,
        "outcome": "ok",
        "logs": [{ "level": "log", "message": body, "timestamp": ts_ms }],
        "exceptions": [],
        "url": "/",
        "method": "-",
        "status": "-",
        "ingestedAt": ts_ms,
    })
}

fn attempt_window_ms(record: &shared::DeploymentRecord) -> Option<(i64, Option<i64>)> {
    let start = DateTime::parse_from_rfc3339(&record.created_at)
        .ok()
        .map(|dt| dt.timestamp_millis())?;
    let serving = record.serving_deployment_id.as_deref() == Some(record.id.as_str());
    let end = if serving {
        None
    } else {
        Some(
            DateTime::parse_from_rfc3339(&record.updated_at)
                .ok()
                .map(|dt| dt.timestamp_millis())
                .unwrap_or(start),
        )
    };
    Some((start, end))
}

/// `GET /operator/v1/deployments/:id/logs?since=&limit=&cursor=&after=`
pub(super) async fn deployment_logs(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let limit = match query.get("limit") {
        None => 100,
        Some(raw) => match raw.parse::<i64>() {
            Ok(value) if (1..=500).contains(&value) => value,
            _ => return validation_error("limit must be between 1 and 500."),
        },
    };
    let result = async {
        let Some(record) = shared::load_deployment(&state.pool, &id).await? else {
            return Ok::<Response, sqlx::Error>(deployment_not_found());
        };
        let Some(app) = crate::db::get_app(&state.pool, &record.app_id).await? else {
            return Ok(err_json(
                StatusCode::NOT_FOUND,
                "operator_error",
                "Project not found.",
            ));
        };
        let now_ms = Utc::now().timestamp_millis();
        let after_raw = query
            .get("after")
            .map(|value| value.as_str())
            .filter(|value| !value.is_empty());
        let clock = if after_raw.is_some() {
            "ingestion"
        } else {
            "event"
        };
        let mut since = match after_raw {
            Some(raw) => {
                let parsed = match parse_follow_after(raw) {
                    Ok(value) => value,
                    Err(()) => {
                        return Ok(validation_error("Invalid deployment log follow cursor."))
                    }
                };
                (parsed - FOLLOW_OVERLAP_MS).max(0)
            }
            None => {
                let since_raw = query
                    .get("since")
                    .map(|value| value.as_str())
                    .filter(|value| !value.is_empty())
                    .unwrap_or("1h");
                match parse_since_ms(since_raw) {
                    Ok(value) => value,
                    Err(()) => return Ok(validation_error(
                        "since must be a duration (such as 1h), ISO date, or epoch milliseconds.",
                    )),
                }
            }
        };
        let mut until = (now_ms / 1000) * 1000;
        let mut offset: usize = 0;
        if let Some(cursor) = query
            .get("cursor")
            .map(|value| value.as_str())
            .filter(|value| !value.is_empty())
        {
            match decode_cursor(cursor, &record.id, clock, now_ms) {
                Ok((cursor_since, cursor_until, cursor_offset)) => {
                    since = cursor_since;
                    until = cursor_until;
                    offset = cursor_offset;
                }
                Err(()) => return Ok(validation_error("Invalid deployment log cursor.")),
            }
        }
        let (attempt_start, attempt_end) = match attempt_window_ms(&record) {
            Some(window) => window,
            None => (since, Some(until)),
        };
        let attempt_end = attempt_end.unwrap_or(until);
        let environment_id = if record.target_kind == "preview" {
            crate::db::get_environment_by_ref(&state.pool, &app.id, &record.source_ref)
                .await
                .ok()
                .flatten()
                .map(|env| env.id)
        } else {
            None
        };
        let readable = !(record.target_kind == "preview" && environment_id.is_none());
        let mut rows: Vec<(i64, String)> = Vec::new();
        if readable {
            if let Ok(scope) = crate::service::observe::telemetry_scope(
                &state.pool,
                &app.id,
                environment_id.as_deref(),
            )
            .await
            {
                let since_us = since.max(0).saturating_mul(1000);
                if let Ok(entries) = crate::db::list_app_logs(
                    &state.pool,
                    &scope.app_id,
                    &scope.environment_id,
                    since_us,
                    10_000,
                )
                .await
                {
                    for (ts_us, body) in entries {
                        let ts_ms = ts_us / 1000;
                        if ts_ms < since
                            || ts_ms >= until
                            || ts_ms < attempt_start
                            || ts_ms > attempt_end
                        {
                            continue;
                        }
                        rows.push((ts_ms, body));
                    }
                }
            }
        }
        rows.sort_by_key(|(ts, _)| *ts);
        let page_len = limit as usize;
        let selected: Vec<&(i64, String)> = rows.iter().skip(offset).take(page_len + 1).collect();
        let has_more = selected.len() > page_len;
        let data: Vec<Value> = selected
            .iter()
            .take(page_len)
            .map(|(ts, body)| log_row(*ts, body))
            .collect();
        let next_cursor = if has_more {
            Some(encode_cursor(&json!({
                "id": record.id,
                "since": since,
                "until": until,
                "offset": offset + page_len,
                "clock": clock,
            })))
        } else {
            None
        };
        Ok(ok_json(json!({
            "data": data,
            "nextCursor": next_cursor,
            "watermark": until.to_string(),
        })))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator deployment logs failed");
        internal_error()
    })
}
