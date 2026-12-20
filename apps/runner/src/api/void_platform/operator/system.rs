//! Operator system overview, health, and audited mutation events.
//!
//! `overview` reads the runner's own counts and recent projects/deployments
//! plus the discovery capability map; `health` runs live checks against the
//! database, Caddy edge, cached bucket probe, and isolation status (plus the
//! trivially true in-process `api` check); `events` pages the operator
//! mutation intents/outcomes recorded by the operator audit middleware.

use std::collections::HashMap;

use axum::{
    extract::{Extension, Query, State},
    response::Response,
};
use serde_json::{json, Value};

use crate::models::App;
use crate::AppState;

use super::{internal_error, ok_json, page_fields, pagination, shared, OperatorAuth};

/// `GET /operator/v1/system/overview`
pub(super) async fn overview(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
) -> Response {
    let result = async {
        let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM principal")
            .fetch_one(&state.pool)
            .await?;
        let projects_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app")
            .fetch_one(&state.pool)
            .await?;
        let deployments_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM target_deployment")
            .fetch_one(&state.pool)
            .await?;
        let project_sql = format!(
            "SELECT {} FROM app ORDER BY created_at DESC, id DESC LIMIT 5",
            crate::db::APP_COLS
        );
        let recent_apps: Vec<App> = sqlx::query_as(sqlx::AssertSqlSafe(project_sql))
            .fetch_all(&state.pool)
            .await?;
        let recent_projects = shared::project_values(&state.pool, &recent_apps).await?;
        let deployment_sql = format!(
            "{} ORDER BY d.created_at DESC, d.id DESC LIMIT 5",
            shared::DEPLOYMENT_SELECT
        );
        let recent_deployments: Vec<shared::DeploymentRecord> =
            sqlx::query_as(sqlx::AssertSqlSafe(deployment_sql))
                .fetch_all(&state.pool)
                .await?;
        let deployments: Vec<Value> = recent_deployments
            .iter()
            .map(|row| shared::deployment_json(row, true))
            .collect();
        Ok::<Response, sqlx::Error>(ok_json(json!({
            "stats": {
                "users": users,
                "projects": projects_count,
                "deployments": deployments_count,
            },
            "projects": recent_projects,
            "deployments": deployments,
            "siteDomain": state.config.base_domain,
            "capabilities": shared::capabilities_json(&state),
            "installationId": Value::Null,
            "version": crate::api::void_platform::discovery::PLATFORM_VERSION,
            // Noite has no Cloudflare Analytics Engine request dataset in the
            // Void shape; top-project traffic lives in its own metrics API.
            "topProjects": [],
        })))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator system overview failed");
        internal_error()
    })
}

fn health_check(name: &str, ok: bool, latency_ms: i64, error: Option<&str>) -> Value {
    let mut check = json!({
        "name": name,
        "ok": ok,
        "latencyMs": latency_ms,
    });
    if let Some(error) = error {
        if let Some(obj) = check.as_object_mut() {
            obj.insert("error".to_string(), Value::String(error.to_string()));
        }
    }
    check
}

/// `GET /operator/v1/system/health`
pub(super) async fn health(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
) -> Response {
    let mut checks: Vec<Value> = vec![health_check("api", true, 0, None)];
    let db_start = std::time::Instant::now();
    let db_ok = sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(&state.pool)
        .await
        .is_ok();
    let db_latency = db_start.elapsed().as_millis() as i64;
    checks.push(health_check(
        "db",
        db_ok,
        db_latency,
        (!db_ok).then_some("Database query failed."),
    ));
    let (edge_ok, edge_detail) = crate::edge::caddy::admin_status();
    checks.push(health_check(
        "edge",
        edge_ok,
        0,
        (!edge_ok).then_some(edge_detail.as_str()),
    ));
    let (bucket_ok, bucket_detail, _) = state.bucket_ok.read().await.clone();
    checks.push(health_check(
        "bucket",
        bucket_ok,
        0,
        (!bucket_ok).then_some(bucket_detail.as_str()),
    ));
    let (isolation_ok, isolation_error) = {
        let iso = state.isolation.read().await;
        let blocked = iso.blocked();
        let failures = if blocked {
            iso.failures().join("; ")
        } else {
            String::new()
        };
        (!blocked, failures)
    };
    checks.push(health_check(
        "isolation",
        isolation_ok,
        0,
        (!isolation_ok).then_some(isolation_error.as_str()),
    ));
    let all_ok = checks
        .iter()
        .all(|check| check.get("ok").and_then(Value::as_bool) == Some(true));
    ok_json(json!({ "checks": checks, "allOk": all_ok }))
}

#[derive(sqlx::FromRow)]
struct EventRow {
    id: String,
    actor_id: String,
    login: String,
    action: String,
    target: String,
    status: String,
    http_status: Option<i64>,
    created_at: String,
}

/// `GET /operator/v1/system/events?page=&limit=`
pub(super) async fn events(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let page = match pagination(&query) {
        Ok(page) => page,
        Err(response) => return response,
    };
    let result = async {
        let rows: Vec<EventRow> = sqlx::query_as(
            "SELECT id, actor_id, login, action, target, status, http_status, created_at \
                 FROM void_operator_event ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
        )
        .bind(page.limit as i64)
        .bind(page.offset as i64)
        .fetch_all(&state.pool)
        .await?;
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM void_operator_event")
            .fetch_one(&state.pool)
            .await?;
        let events: Vec<Value> = rows
            .into_iter()
            .map(|row| {
                json!({
                    "id": row.id,
                    "user_id": row.actor_id,
                    "login": row.login,
                    "action": row.action,
                    "target": row.target,
                    "status": row.status,
                    "http_status": row.http_status,
                    "created_at": row.created_at,
                })
            })
            .collect();
        let mut out = page_fields(page, total);
        if let Some(obj) = out.as_object_mut() {
            obj.insert("events".to_string(), Value::Array(events));
        }
        Ok::<Response, sqlx::Error>(ok_json(out))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator system events failed");
        internal_error()
    })
}
