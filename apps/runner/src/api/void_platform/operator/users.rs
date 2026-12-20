//! Operator user administration: list/show/role/plan/suspend/restore/delete.
//!
//! A Noite "user" in the operator view is a `principal` row. Platform admin
//! standing is the authority's own `instance:admin` standing (instance-scoped
//! entitlement or live bearer grant); only `operator` principals may hold it.
//! Suspension is the principal's `disabled_at` bit (which disables every
//! grant/session through `authority::authenticate`) plus the operator's
//! human-readable reason in `void_operator_user`.

use std::collections::HashMap;

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::Response,
};
use chrono::Datelike;
use serde_json::{json, Value};
use sqlx::SqliteConnection;

use crate::authority::{self, AuditEntry};
use crate::models;
use crate::service;
use crate::AppState;

use super::{
    authority_audit, dry_run, err_json, err_json_details, internal_error, ok_json, page_fields,
    pagination, preview, shared, string_field, OperatorAuth, OperatorBody,
};

fn last_admin_error() -> Response {
    err_json(
        StatusCode::CONFLICT,
        "last_admin",
        "The last active administrator cannot be deleted, suspended, or demoted.",
    )
}

fn user_not_found() -> Response {
    err_json(StatusCode::NOT_FOUND, "operator_error", "User not found")
}

fn target_of(principal: &shared::PrincipalRow) -> Value {
    json!({ "id": principal.id, "login": principal.login() })
}

async fn owned_project_summaries(
    pool: &sqlx::SqlitePool,
    user_id: &str,
) -> sqlx::Result<Vec<Value>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, slug FROM app WHERE user_id = ? ORDER BY created_at DESC, id DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, slug)| json!({ "id": id, "slug": slug }))
        .collect())
}

async fn write_audit_tx(
    conn: &mut SqliteConnection,
    auth: &OperatorAuth,
    action: &str,
    target_id: Option<&str>,
    outcome: &str,
) -> sqlx::Result<()> {
    authority::write_audit(
        &mut *conn,
        &AuditEntry {
            actor_id: auth.access.principal_id.clone(),
            grant_id: auth.access.grant_id.clone(),
            action: action.to_string(),
            project_id: None,
            target_id: target_id.map(str::to_string),
            sha: None,
            scopes: auth.access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
}

/// `GET /operator/v1/users?search=&page=&limit=`
pub(super) async fn list_users(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let page = match pagination(&query) {
        Ok(page) => page,
        Err(response) => return response,
    };
    let search = query.get("search").cloned();
    let result = async {
        let (rows, total): (Vec<shared::PrincipalRow>, i64) = match &search {
            Some(needle) => {
                let pattern = format!("%{needle}%");
                let rows = sqlx::query_as::<_, shared::PrincipalRow>(sqlx::AssertSqlSafe(format!(
                    "SELECT {} FROM principal \
                     WHERE LOWER(display) LIKE LOWER(?) OR LOWER(id) LIKE LOWER(?) \
                     ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
                    shared::PRINCIPAL_COLS
                )))
                .bind(&pattern)
                .bind(&pattern)
                .bind(page.limit as i64)
                .bind(page.offset as i64)
                .fetch_all(&state.pool)
                .await?;
                let total: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM principal \
                     WHERE LOWER(display) LIKE LOWER(?) OR LOWER(id) LIKE LOWER(?)",
                )
                .bind(&pattern)
                .bind(&pattern)
                .fetch_one(&state.pool)
                .await?;
                (rows, total)
            }
            None => {
                let rows = sqlx::query_as::<_, shared::PrincipalRow>(sqlx::AssertSqlSafe(format!(
                    "SELECT {} FROM principal ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
                    shared::PRINCIPAL_COLS
                )))
                .bind(page.limit as i64)
                .bind(page.offset as i64)
                .fetch_all(&state.pool)
                .await?;
                let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM principal")
                    .fetch_one(&state.pool)
                    .await?;
                (rows, total)
            }
        };
        let ids: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
        let admins = shared::admin_standing_map(&state.pool, &ids).await?;
        let reasons = shared::suspended_reason_map(&state.pool, &ids).await?;
        let users: Vec<Value> = rows
            .iter()
            .map(|row| {
                let is_admin = admins.contains(&row.id);
                let suspended = if row.disabled_at.is_some() {
                    reasons.get(&row.id).map(String::as_str)
                } else {
                    None
                };
                shared::user_json(row, is_admin, suspended)
            })
            .collect();
        let mut out = page_fields(page, total);
        if let Some(obj) = out.as_object_mut() {
            obj.insert("users".to_string(), Value::Array(users));
        }
        Ok::<Response, sqlx::Error>(ok_json(out))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator user list failed");
        internal_error()
    })
}

/// `GET /operator/v1/users/:id`: the user row, owned projects, today's deploy
/// count, and the zero-usage shape (Noite has no Void Analytics Engine; the
/// fields stay the contract's zero values rather than inventing numbers).
pub(super) async fn get_user(
    State(state): State<AppState>,
    Extension(_auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
) -> Response {
    let result = async {
        let Some(principal) = shared::get_principal(&state.pool, &id).await? else {
            return Ok::<Response, sqlx::Error>(user_not_found());
        };
        let admins =
            shared::admin_standing_map(&state.pool, std::slice::from_ref(&principal.id)).await?;
        let is_admin = admins.contains(&principal.id);
        let reason = shared::suspended_reason_for(&state.pool, &principal).await?;
        let user = shared::user_json(&principal, is_admin, reason.as_deref());
        let apps = shared::apps_for_user(&state.pool, &principal.id).await?;
        let projects = shared::project_values(&state.pool, &apps).await?;
        let deploys_today: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM target_deployment d \
             JOIN deployment_target t ON t.id = d.target_id \
             JOIN app a ON a.id = t.app_id \
             WHERE a.user_id = ? AND date(d.created_at) = date('now')",
        )
        .bind(&principal.id)
        .fetch_one(&state.pool)
        .await?;
        let now = chrono::Utc::now();
        let billing_period_start = chrono::NaiveDate::from_ymd_opt(now.year(), now.month(), 1)
            .map(|date| format!("{}T00:00:00.000Z", date.format("%Y-%m-%d")))
            .unwrap_or_else(models::now_iso);
        let usage_projects: Vec<Value> = apps
            .iter()
            .map(|app| {
                json!({
                    "projectId": app.id,
                    "slug": app.slug,
                    "requests": 0,
                    "bandwidthBytes": 0,
                    "browserRuntimeSeconds": 0,
                })
            })
            .collect();
        Ok::<Response, sqlx::Error>(ok_json(json!({
            "user": user,
            "projects": projects,
            "deploysToday": deploys_today,
            "usage": {
                "billingPeriodStart": billing_period_start,
                "totalRequests": 0,
                "totalBandwidth": 0,
                "totalBrowserRuntimeSeconds": 0,
                "projects": usage_projects,
            },
        })))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator user read failed");
        internal_error()
    })
}

/// `POST /operator/v1/users/:id/role {role: admin|user}`
pub(super) async fn set_role(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    let role = match body.0.get("role").and_then(Value::as_str) {
        Some(value @ ("admin" | "user")) => value.to_string(),
        _ => {
            return err_json(
                StatusCode::BAD_REQUEST,
                "invalid_argument",
                "Platform role must be user or admin.",
            )
        }
    };
    let is_dry = dry_run(&body.0);
    let result = async {
        let Some(principal) = shared::get_principal(&state.pool, &id).await? else {
            return Ok::<Response, sqlx::Error>(user_not_found());
        };
        let admins =
            shared::admin_standing_map(&state.pool, std::slice::from_ref(&principal.id)).await?;
        let previous_role = if admins.contains(&principal.id) {
            "admin"
        } else {
            "user"
        };
        if role == "admin" && principal.kind != "operator" {
            return Ok(err_json(
                StatusCode::BAD_REQUEST,
                "invalid_argument",
                "instance:admin requires an operator principal",
            ));
        }
        if role == "user"
            && previous_role == "admin"
            && !shared::has_other_active_admin_pool(&state.pool, &principal.id).await?
        {
            return Ok(last_admin_error());
        }
        let target = target_of(&principal);
        let changed = previous_role != role;
        if is_dry {
            return Ok(ok_json(preview(
                "user.role",
                target,
                json!({ "previousRole": previous_role, "role": role, "changed": changed }),
            )));
        }
        let mut tx = authority::begin_immediate(&state.pool).await?;
        let Some(live) = shared::get_principal_conn(&mut tx, &id).await? else {
            tx.rollback().await.ok();
            return Ok(user_not_found());
        };
        let live_previous = if shared::admin_standing_conn(&mut tx, &live.id).await? {
            "admin"
        } else {
            "user"
        };
        if role == "user"
            && live_previous == "admin"
            && shared::would_remove_last_admin(&mut tx, &live.id).await?
        {
            tx.rollback().await.ok();
            return Ok(last_admin_error());
        }
        let changed = live_previous != role;
        if changed {
            if role == "admin" {
                shared::grant_instance_admin_standing(&mut tx, &live.id).await?;
            } else {
                shared::revoke_instance_admin_standing(&mut tx, &live.id).await?;
            }
        }
        write_audit_tx(&mut tx, &auth, "operator.user.role", Some(&live.id), "ok").await?;
        tx.commit().await?;
        Ok(ok_json(json!({
            "action": "user.role",
            "target": target_of(&live),
            "previousRole": live_previous,
            "role": role,
            "changed": changed,
        })))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator user role change failed");
        internal_error()
    })
}

/// `POST /operator/v1/users/:id/plan {plan}`
///
/// Noite has one built-in plan until a plan catalog is configured; setting
/// that plan is an idempotent no-op, any other plan is an honest structured
/// refusal (never a fake success).
pub(super) async fn set_plan(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    let plan = match string_field(&body.0, "plan", 512, false) {
        Ok(Some(plan)) => plan,
        Ok(None) => String::new(),
        Err(response) => return response,
    };
    let is_dry = dry_run(&body.0);
    let result = async {
        if plan != "noite" {
            return Ok::<Response, sqlx::Error>(err_json(
                StatusCode::NOT_IMPLEMENTED,
                "capability_unavailable",
                "Noite has no plan catalog; only the built-in \"noite\" plan is available.",
            ));
        }
        let Some(principal) = shared::get_principal(&state.pool, &id).await? else {
            return Ok(user_not_found());
        };
        let target = target_of(&principal);
        if is_dry {
            let apps = shared::apps_for_user(&state.pool, &principal.id).await?;
            let projects: Vec<Value> = apps
                .iter()
                .map(|app| json!({ "id": app.id, "slug": app.slug }))
                .collect();
            return Ok(ok_json(preview(
                "user.plan",
                target,
                json!({
                    "previousPlan": "noite",
                    "plan": "noite",
                    "projects": projects,
                }),
            )));
        }
        authority_audit(
            &state.pool,
            &auth,
            "operator.user.plan",
            None,
            Some(&principal.id),
            None,
            "ok",
        )
        .await;
        Ok(ok_json(json!({
            "action": "user.plan",
            "target": target,
            "plan": "noite",
            "cleanupComplete": true,
        })))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator user plan change failed");
        internal_error()
    })
}

/// `POST /operator/v1/users/:id/suspend {reason?}`
pub(super) async fn suspend_user(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    let reason = match string_field(&body.0, "reason", 1000, true) {
        Ok(Some(reason)) => reason,
        Ok(None) => "admin_suspended".to_string(),
        Err(response) => return response,
    };
    if matches!(
        reason.as_str(),
        "requests_exceeded" | "sandbox_runtime_exceeded"
    ) {
        return err_json(
            StatusCode::BAD_REQUEST,
            "operator_error",
            "Reserved reason: automatic usage enforcement reasons cannot be used for an admin suspension.",
        );
    }
    let is_dry = dry_run(&body.0);
    let result = async {
        let Some(principal) = shared::get_principal(&state.pool, &id).await? else {
            return Ok::<Response, sqlx::Error>(user_not_found());
        };
        let admins = shared::admin_standing_map(&state.pool, std::slice::from_ref(&principal.id))
            .await?;
        let is_admin = admins.contains(&principal.id);
        if is_admin && !shared::has_other_active_admin_pool(&state.pool, &principal.id).await? {
            return Ok(last_admin_error());
        }
        let projects = owned_project_summaries(&state.pool, &principal.id).await?;
        let target = target_of(&principal);
        if is_dry {
            return Ok(ok_json(preview(
                "user.suspend",
                target,
                json!({
                    "reason": reason,
                    "projects": projects,
                    "effect": "Requests, cron jobs and queue delivery stop for these projects. Queue messages are dropped when their retries run out: after about 3 hours by default, at once with maxRetries 0. Restore does not bring them back.",
                }),
            )));
        }
        let mut tx = authority::begin_immediate(&state.pool).await?;
        let Some(live) = shared::get_principal_conn(&mut tx, &id).await? else {
            tx.rollback().await.ok();
            return Ok(user_not_found());
        };
        let live_admin = shared::admin_standing_conn(&mut tx, &live.id).await?;
        if live_admin && shared::would_remove_last_admin(&mut tx, &live.id).await? {
            tx.rollback().await.ok();
            return Ok(last_admin_error());
        }
        if live.disabled_at.is_none() {
            authority::disable_principal(&mut tx, &auth.access.principal_id, &live.id).await?;
            sqlx::query(
                "UPDATE void_operator_session SET revoked_at = ? \
                 WHERE principal_id = ? AND revoked_at IS NULL",
            )
            .bind(models::now_iso())
            .bind(&live.id)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "INSERT INTO void_operator_user (principal_id, suspended_reason, updated_at) \
             VALUES (?, ?, ?) \
             ON CONFLICT(principal_id) DO UPDATE SET \
             suspended_reason = excluded.suspended_reason, updated_at = excluded.updated_at",
        )
        .bind(&live.id)
        .bind(&reason)
        .bind(models::now_iso())
        .execute(&mut *tx)
        .await?;
        write_audit_tx(
            &mut tx,
            &auth,
            "operator.user.suspend",
            Some(&live.id),
            "ok",
        )
        .await?;
        tx.commit().await?;
        Ok(ok_json(json!({
            "action": "user.suspend",
            "target": target_of(&live),
            "reason": reason,
        })))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator user suspend failed");
        internal_error()
    })
}

/// `POST /operator/v1/users/:id/restore {}`
pub(super) async fn restore_user(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    let is_dry = dry_run(&body.0);
    let result = async {
        let Some(principal) = shared::get_principal(&state.pool, &id).await? else {
            return Ok::<Response, sqlx::Error>(user_not_found());
        };
        let target = target_of(&principal);
        let previous_reason = shared::suspended_reason_for(&state.pool, &principal).await?;
        let projects = owned_project_summaries(&state.pool, &principal.id).await?;
        if is_dry {
            return Ok(ok_json(preview(
                "user.restore",
                target,
                json!({
                    "previousReason": previous_reason,
                    "projects": projects,
                }),
            )));
        }
        let mut tx = authority::begin_immediate(&state.pool).await?;
        let Some(live) = shared::get_principal_conn(&mut tx, &id).await? else {
            tx.rollback().await.ok();
            return Ok(user_not_found());
        };
        if live.disabled_at.is_some() {
            authority::enable_principal(&mut tx, &auth.access.principal_id, &live.id).await?;
        }
        sqlx::query("DELETE FROM void_operator_user WHERE principal_id = ?")
            .bind(&live.id)
            .execute(&mut *tx)
            .await?;
        write_audit_tx(
            &mut tx,
            &auth,
            "operator.user.restore",
            Some(&live.id),
            "ok",
        )
        .await?;
        tx.commit().await?;
        Ok(ok_json(json!({
            "action": "user.restore",
            "target": target_of(&live),
            "cleanupComplete": true,
        })))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator user restore failed");
        internal_error()
    })
}

/// `POST /operator/v1/users/:id/delete {}`: delete up to 8 owned projects per
/// request (matching upstream's bounded teardown), then the principal itself.
/// A partial teardown answers 409 `partial_failure` with the deleted list so
/// re-running the same command continues safely.
pub(super) async fn delete_user(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    const PROJECTS_PER_USER_DELETION: usize = 8;
    let is_dry = dry_run(&body.0);
    let result = async {
        let Some(principal) = shared::get_principal(&state.pool, &id).await? else {
            return Ok::<Response, sqlx::Error>(user_not_found());
        };
        let admins = shared::admin_standing_map(&state.pool, std::slice::from_ref(&principal.id))
            .await?;
        let was_admin = admins.contains(&principal.id);
        if was_admin && !shared::has_other_active_admin_pool(&state.pool, &principal.id).await? {
            return Ok(last_admin_error());
        }
        let projects = owned_project_summaries(&state.pool, &principal.id).await?;
        let target = target_of(&principal);
        if is_dry {
            return Ok(ok_json(preview(
                "user.delete",
                target,
                json!({
                    "projects": projects,
                    "deletesAllProjectResources": true,
                }),
            )));
        }
        // Revoke every credential of the target before touching external
        // state: the mutation is authorized now, and a partial teardown must
        // never leave the account usable. Match upstream's admin revocation.
        let mut tx = authority::begin_immediate(&state.pool).await?;
        let Some(live) = shared::get_principal_conn(&mut tx, &id).await? else {
            tx.rollback().await.ok();
            return Ok(user_not_found());
        };
        let live_admin = shared::admin_standing_conn(&mut tx, &live.id).await?;
        if live_admin && shared::would_remove_last_admin(&mut tx, &live.id).await? {
            tx.rollback().await.ok();
            return Ok(last_admin_error());
        }
        // Disable the principal in the same transaction as credential
        // revocation: a passkey/API login racing the teardown cannot create a
        // fresh project after the pre-loop snapshot. The direct UPDATE does
        // not require the principal to have been enabled first.
        sqlx::query(
            "UPDATE principal SET disabled_at = COALESCE(disabled_at, ?) WHERE id = ?",
        )
        .bind(models::now_iso())
        .bind(&live.id)
        .execute(&mut *tx)
        .await?;
        shared::revoke_instance_admin_standing(&mut tx, &live.id).await?;
        authority::revoke_principal_grants(&mut tx, &live.id).await?;
        authority::revoke_principal_sessions(&mut *tx, &live.id).await?;
        // Audit the credential revocation in the transaction that commits it,
        // so a later partial teardown still has an audit row.
        write_audit_tx(
            &mut tx,
            &auth,
            "operator.user.delete",
            Some(&live.id),
            "ok",
        )
        .await?;
        tx.commit().await?;

        let apps = shared::apps_for_user(&state.pool, &live.id).await?;
        let batch: Vec<_> = apps
            .into_iter()
            .take(PROJECTS_PER_USER_DELETION)
            .collect();
        let mut deleted_projects: Vec<String> = Vec::new();
        for app in &batch {
            match service::projects::delete(&state, &app.id).await {
                Ok(_) => {
                    deleted_projects.push(app.id.clone());
                }
                Err(error) => {
                    authority_audit(
                        &state.pool,
                        &auth,
                        "operator.user.delete",
                        None,
                        Some(&live.id),
                        None,
                        "partial",
                    )
                    .await;
                    let current_project = Some(app.id.clone());
                    let message = format!(
                        "User deletion incomplete. Some projects or resources may already be removed.{} Inspect the user before retrying.",
                        if live_admin {
                            " Administrator access remains revoked."
                        } else {
                            ""
                        }
                    );
                    return Ok(err_json_details(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "partial_failure",
                        message,
                        Some(json!({
                            "partial": true,
                            "target": target_of(&live),
                            "deletedProjects": deleted_projects,
                            "currentProject": current_project,
                            "warnings": [error.to_string()],
                            "adminAccessRevoked": live_admin,
                        })),
                    ));
                }
            }
        }
        // Re-scan after the batch instead of trusting the pre-loop snapshot.
        let remaining: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE user_id = ?")
                .bind(&live.id)
                .fetch_one(&state.pool)
                .await?;
        if remaining > 0 {
            authority_audit(
                &state.pool,
                &auth,
                "operator.user.delete",
                None,
                Some(&live.id),
                None,
                "partial",
            )
            .await;
            let message = format!(
                "Deleted {} projects; {} remain. Run the user deletion again to continue.{}",
                deleted_projects.len(),
                remaining,
                if live_admin {
                    " Administrator access remains revoked."
                } else {
                    ""
                }
            );
            return Ok(err_json_details(
                StatusCode::CONFLICT,
                "partial_failure",
                message,
                Some(json!({
                    "partial": true,
                    "target": target_of(&live),
                    "deletedProjects": deleted_projects,
                    "remainingProjects": remaining,
                    "warnings": [],
                    "adminAccessRevoked": live_admin,
                })),
            ));
        }
        // Delete the principal atomically with one last ownership check: a
        // project created by another actor during teardown must leave the
        // principal row in place rather than orphan a dead-owner app.
        let mut tx = authority::begin_immediate(&state.pool).await?;
        let remaining: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE user_id = ?")
                .bind(&live.id)
                .fetch_one(&mut *tx)
                .await?;
        if remaining > 0 {
            tx.rollback().await.ok();
            authority_audit(
                &state.pool,
                &auth,
                "operator.user.delete",
                None,
                Some(&live.id),
                None,
                "partial",
            )
            .await;
            let message = format!(
                "Deleted {} projects; {} remain. Run the user deletion again to continue.{}",
                deleted_projects.len(),
                remaining,
                if live_admin {
                    " Administrator access remains revoked."
                } else {
                    ""
                }
            );
            return Ok(err_json_details(
                StatusCode::CONFLICT,
                "partial_failure",
                message,
                Some(json!({
                    "partial": true,
                    "target": target_of(&live),
                    "deletedProjects": deleted_projects,
                    "remainingProjects": remaining,
                    "warnings": [],
                    "adminAccessRevoked": live_admin,
                })),
            ));
        }
        // The principal row itself goes last; every per-principal table has
        // ON DELETE CASCADE from `principal`. The revocation tx already wrote
        // the audit row (audit_log has no FK).
        sqlx::query("DELETE FROM principal WHERE id = ?")
            .bind(&live.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(ok_json(json!({
            "action": "user.delete",
            "target": target_of(&live),
            "deleted": true,
            "deletedProjects": deleted_projects,
            "warnings": [],
        })))
    }
    .await;
    result.unwrap_or_else(|error| {
        tracing::error!(error = %error, "operator user delete failed");
        internal_error()
    })
}
