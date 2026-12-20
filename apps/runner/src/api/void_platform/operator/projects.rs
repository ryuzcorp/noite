//! Operator project administration: list/show/delete/owner.
//!
//! A Void project is a Noite `app` row (slug 1:1, see `void_platform`).
//! Operator reads expose the project plus the owned resources/domains/builds
//! and deployments the CLI's `platform project show` expects. Ownership is
//! the app's `user_id` (a principal id); Noite has no multi-user project
//! membership or billing-period ledger, so the upstream role/usage transfer
//! fields are reported honestly as null/identity-only and routing convergence
//! is the database write itself.

use std::collections::HashMap;

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{json, Value};
use sqlx::{SqliteConnection, SqlitePool};

use crate::authority::{self, AuditEntry};
use crate::models::{self, App};
use crate::service;
use crate::AppState;

use super::{
    dry_run, err_json, err_json_details, internal_error, ok_json, page_fields, pagination, preview,
    shared, string_field, OperatorAuth, OperatorBody,
};

fn project_not_found() -> Response {
    err_json(StatusCode::NOT_FOUND, "operator_error", "Project not found")
}

async fn project_resources(pool: &SqlitePool, app_id: &str) -> sqlx::Result<Vec<Value>> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT manifest_json FROM void_deployment_meta WHERE deployment_id = ( \
         SELECT serving_deployment_id FROM deployment_target \
         WHERE app_id = ? AND source_ref = 'production')",
    )
    .bind(app_id)
    .fetch_all(pool)
    .await?;
    let mut out = Vec::new();
    for (manifest_json,) in rows.iter().take(1) {
        let manifest: Value = serde_json::from_str(manifest_json).unwrap_or(Value::Null);
        let bindings = manifest.get("bindings");
        for (key, kind) in [
            ("d1", "d1"),
            ("kv", "kv"),
            ("r2", "r2"),
            ("hyperdrive", "hyperdrive"),
        ] {
            for name in bindings
                .and_then(|b| b.get(key))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                if let Some(name) = name.as_str() {
                    out.push(json!({
                        "project_id": app_id,
                        "type": kind,
                        "binding_name": name,
                    }));
                }
            }
        }
    }
    Ok(out)
}

async fn project_domains(pool: &SqlitePool, app_id: &str) -> sqlx::Result<Vec<Value>> {
    let rows: Vec<(String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT hostname, status, verified_at, created_at FROM app_domain \
         WHERE app_id = ? ORDER BY created_at ASC, hostname ASC",
    )
    .bind(app_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(hostname, status, verified_at, created_at)| {
            json!({
                "id": hostname,
                "project_id": app_id,
                "hostname": hostname,
                "status": if status == "verified" { "active" } else { "pending" },
                "verified_at": verified_at,
                "created_at": created_at,
            })
        })
        .collect())
}

/// `GET /operator/v1/projects?user=&search=&page=&limit=`
pub(super) async fn list_projects(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let page = match pagination(&query) {
        Ok(page) => page,
        Err(response) => return response,
    };
    let user = query
        .get("user")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let search = query.get("search").cloned();
    let result = async {
        let mut conditions: Vec<String> = Vec::new();
        let mut binds: Vec<String> = Vec::new();
        if let Some(user) = &user {
            conditions.push("user_id = ?".to_string());
            binds.push(user.clone());
        }
        if let Some(needle) = &search {
            let pattern = format!("%{needle}%");
            conditions.push(
                "(LOWER(slug) LIKE LOWER(?) OR LOWER(id) LIKE LOWER(?) OR EXISTS ( \
                 SELECT 1 FROM principal p WHERE p.id = app.user_id \
                 AND LOWER(p.display) LIKE LOWER(?)))"
                    .to_string(),
            );
            binds.push(pattern.clone());
            binds.push(pattern.clone());
            binds.push(pattern);
        }
        let where_sql = if conditions.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conditions.join(" AND "))
        };
        let select_sql = format!(
            "SELECT {} FROM app{} ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
            crate::db::APP_COLS,
            where_sql
        );
        let mut q = sqlx::query_as::<_, App>(sqlx::AssertSqlSafe(select_sql));
        for value in &binds {
            q = q.bind(value);
        }
        q = q.bind(page.limit as i64).bind(page.offset as i64);
        let rows = q.fetch_all(&state.pool).await?;
        let count_sql = format!("SELECT COUNT(*) FROM app{where_sql}");
        let mut q = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(count_sql));
        for value in &binds {
            q = q.bind(value);
        }
        let total = q.fetch_one(&state.pool).await?;
        let projects = shared::project_values(&state.pool, &rows).await?;
        let mut out = page_fields(page, total);
        if let Some(obj) = out.as_object_mut() {
            obj.insert("projects".to_string(), Value::Array(projects));
        }
        Ok::<Response, sqlx::Error>(ok_json(out))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator project list failed");
        internal_error()
    })
}

/// `GET /operator/v1/projects/:id`: project, recent deployments, resources,
/// owner, domains, builds, AI logging status, and browser rate.
pub(super) async fn get_project(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
) -> Response {
    let result = async {
        let Some(app) = crate::db::get_app(&state.pool, id.trim()).await? else {
            return Ok::<Response, sqlx::Error>(project_not_found());
        };
        let deployments: Vec<Value> = {
            let sql = format!(
                "{} WHERE t.app_id = ? ORDER BY d.created_at DESC, d.id DESC LIMIT 10",
                shared::DEPLOYMENT_SELECT
            );
            let rows: Vec<shared::DeploymentRecord> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(&app.id)
                .fetch_all(&state.pool)
                .await?;
            rows.iter()
                .map(|row| shared::deployment_json(row, false))
                .collect()
        };
        let resources = project_resources(&state.pool, &app.id).await?;
        let domains = project_domains(&state.pool, &app.id).await?;
        let builds = shared::project_builds(&state.pool, &app.id, &app.user_id, 20).await?;
        let owner = match shared::get_principal(&state.pool, &app.user_id).await? {
            Some(principal) => {
                let admins =
                    shared::admin_standing_map(&state.pool, std::slice::from_ref(&principal.id))
                        .await?;
                let reason = shared::suspended_reason_for(&state.pool, &principal).await?;
                shared::user_json(
                    &principal,
                    admins.contains(&principal.id),
                    reason.as_deref(),
                )
            }
            None => Value::Null,
        };
        let mut projects = shared::project_values(&state.pool, std::slice::from_ref(&app)).await?;
        let project = projects.pop().unwrap_or(Value::Null);
        Ok::<Response, sqlx::Error>(ok_json(json!({
            "project": project,
            "deployments": deployments,
            "resources": resources,
            "owner": owner,
            "domains": domains,
            "builds": builds,
            "aiLogging": {
                "mode": "off",
                "effective": "off",
                "source": "project",
                "published": Value::Null,
                "publishedAt": Value::Null,
                "state": "applied",
            },
            "browserRate": {
                "override": Value::Null,
                "plan": 0,
                "effective": 0,
            },
        })))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator project read failed");
        internal_error()
    })
}

/// `POST /operator/v1/projects/:id/delete {}`
pub(super) async fn delete_project(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    let is_dry = dry_run(&body.0);
    let result = async {
        let Some(app) = crate::db::get_app(&state.pool, id.trim()).await? else {
            return Ok::<Response, sqlx::Error>(project_not_found());
        };
        let target = json!({ "id": app.id, "slug": app.slug, "userId": app.user_id });
        if is_dry {
            let resources = project_resources(&state.pool, &app.id).await?;
            let domains = project_domains(&state.pool, &app.id).await?;
            return Ok(ok_json(preview(
                "project.delete",
                target,
                json!({ "resources": resources, "domains": domains }),
            )));
        }
        match service::projects::delete(&state, &app.id).await {
            Ok(_) => {
                state.state_sync.mark_dirty();
                super::authority_audit(
                    &state.pool,
                    &auth,
                    "operator.project.delete",
                    Some(&app.id),
                    None,
                    None,
                    "ok",
                )
                .await;
                Ok(ok_json(json!({
                    "action": "project.delete",
                    "target": target,
                    "deleted": true,
                    "warnings": [],
                })))
            }
            Err(error) => Ok(err_json_details(
                StatusCode::INTERNAL_SERVER_ERROR,
                "partial_failure",
                "Project deletion incomplete. Some resources may already be removed; inspect the project before retrying.",
                Some(json!({ "partial": true, "target": target, "error": error.to_string() })),
            )),
        }
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator project delete failed");
        internal_error()
    })
}

async fn ownership_blockers(conn: &mut SqliteConnection, app_id: &str) -> sqlx::Result<Vec<Value>> {
    let mut blockers = Vec::new();
    let deployments: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT d.id, d.intent, d.status FROM target_deployment d \
         JOIN deployment_target t ON t.id = d.target_id \
         WHERE t.app_id = ? AND d.status IN \
         ('queued','building','checking','staging','migrating','activating') \
         ORDER BY d.created_at ASC, d.id ASC",
    )
    .bind(app_id)
    .fetch_all(&mut *conn)
    .await?;
    for (id, intent, status) in deployments {
        blockers.push(json!({
            "kind": if intent == "rollback" { "rollback" } else { "deployment" },
            "id": id,
            "status": shared::deployment_status_word_str(&status),
        }));
    }
    let builds: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, status FROM project_build \
         WHERE project_id = ? AND status IN ('queued','running') \
         ORDER BY created_at ASC, id ASC",
    )
    .bind(app_id)
    .fetch_all(&mut *conn)
    .await?;
    for (id, status) in builds {
        blockers.push(json!({
            "kind": "build",
            "id": id,
            "status": shared::build_status_word(&status),
        }));
    }
    Ok(blockers)
}

async fn owner_account_summary(pool: &SqlitePool, principal_id: &str) -> sqlx::Result<Value> {
    match shared::get_principal(pool, principal_id).await? {
        Some(principal) => {
            let reason = shared::suspended_reason_for(pool, &principal).await?;
            let display = principal.display.trim();
            Ok(json!({
                "id": principal.id,
                "login": principal.login(),
                "email": if display.contains('@') {
                    Value::String(display.to_string())
                } else {
                    Value::Null
                },
                "plan": "noite",
                "suspended": principal.disabled_at.is_some(),
                "suspendedReason": if principal.disabled_at.is_some() {
                    Value::String(reason.unwrap_or_else(|| "admin_suspended".to_string()))
                } else {
                    Value::Null
                },
            }))
        }
        None => Ok(json!({ "id": principal_id, "deleted": true })),
    }
}

/// `POST /operator/v1/projects/:id/owner {userId}`
pub(super) async fn transfer_owner(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    let user_id = match string_field(&body.0, "userId", 512, false) {
        Ok(Some(value)) => value,
        Ok(None) => String::new(),
        Err(response) => return response,
    };
    let is_dry = dry_run(&body.0);
    let result = async {
        let Some(app) = crate::db::get_app(&state.pool, id.trim()).await? else {
            return Ok::<Response, sqlx::Error>(project_not_found());
        };
        let Some(new_owner) = shared::get_principal(&state.pool, &user_id).await? else {
            return Ok(err_json(
                StatusCode::NOT_FOUND,
                "operator_error",
                "User not found",
            ));
        };
        let mut conn = state.pool.acquire().await?;
        let blockers = ownership_blockers(&mut conn, &app.id).await?;
        drop(conn);
        let current_summary = owner_account_summary(&state.pool, &app.user_id).await?;
        let new_summary = owner_account_summary(&state.pool, &new_owner.id).await?;
        let domains = project_domains(&state.pool, &app.id).await?;
        let mut routing_updates = vec![Value::String(app.slug.clone())];
        for domain in &domains {
            if let Some(hostname) = domain.get("hostname").and_then(Value::as_str) {
                routing_updates.push(Value::String(format!("domain:{hostname}")));
            }
        }
        let target = json!({ "id": app.id, "slug": app.slug, "userId": new_owner.id });
        if is_dry {
            let changed_now = app.user_id != new_owner.id;
            let details = json!({
                "currentOwner": current_summary,
                "previousOwner": current_summary,
                "newOwner": new_summary,
                "changed": changed_now,
                // Noite has no project-member roles or ownership-period ledger.
                "formerOwnerRole": Value::Null,
                "targetPreviousRole": Value::Null,
                "blockers": blockers,
                "github": Value::Null,
                "routingUpdates": routing_updates,
                "counterUpdates": {
                    "detachUserId": if changed_now {
                        Value::String(app.user_id.clone())
                    } else {
                        Value::Null
                    },
                    "attachUserId": new_owner.id,
                },
                "usageTransfer": "non-retroactive",
            });
            return Ok(ok_json(preview("project.owner", target, details)));
        }
        let mut tx = authority::begin_immediate(&state.pool).await?;
        let live_owner: Option<String> = sqlx::query_scalar("SELECT user_id FROM app WHERE id = ?")
            .bind(&app.id)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(live_owner) = live_owner else {
            tx.rollback().await.ok();
            return Ok(project_not_found());
        };
        let live_changed = live_owner != new_owner.id;
        if live_changed {
            match shared::get_principal_conn(&mut tx, &new_owner.id).await {
                Ok(Some(_)) => {}
                Ok(None) => {
                    tx.rollback().await.ok();
                    return Ok(err_json(
                        StatusCode::NOT_FOUND,
                        "operator_error",
                        "User not found",
                    ));
                }
                Err(error) => {
                    tx.rollback().await.ok();
                    return Err(error);
                }
            }
            let blockers = ownership_blockers(&mut tx, &app.id).await?;
            if !blockers.is_empty() {
                tx.rollback().await.ok();
                return Ok(err_json_details(
                    StatusCode::CONFLICT,
                    "ownership_transfer_blocked",
                    "Project ownership cannot change while project work or a managed Sandbox controller remains.",
                    Some(json!({ "blockers": blockers })),
                ));
            }
            let now = models::now_iso();
            sqlx::query("UPDATE app SET user_id = ?, updated_at = ? WHERE id = ?")
                .bind(&new_owner.id)
                .bind(&now)
                .bind(&app.id)
                .execute(&mut *tx)
                .await?;
        }
        authority::write_audit(
            &mut *tx,
            &AuditEntry {
                actor_id: auth.access.principal_id.clone(),
                grant_id: auth.access.grant_id.clone(),
                action: "operator.project.owner".to_string(),
                project_id: Some(app.id.clone()),
                target_id: None,
                sha: None,
                scopes: auth.access.scopes.clone(),
                outcome: "ok".to_string(),
            },
        )
        .await?;
        tx.commit().await?;
        let transferred_at = if live_changed {
            models::now_iso()
        } else {
            app.created_at.clone()
        };
        Ok(ok_json(json!({
            "action": "project.owner",
            "target": target,
            "previousOwner": current_summary,
            "newOwner": new_summary,
            "transferredAt": transferred_at,
            "formerOwnerRole": Value::Null,
            "changed": live_changed,
            "convergence": {
                "countersComplete": true,
                "routingComplete": true,
                "aiLoggingComplete": true,
            },
        })))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator project owner transfer failed");
        internal_error()
    })
}
