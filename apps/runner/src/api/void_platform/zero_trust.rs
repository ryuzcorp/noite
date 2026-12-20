//! Void platform Zero Trust / project protection surface, mapped onto
//! Noite's own per-project protection and Noite ID.
//!
//! Noite has no Cloudflare Access organization, reusable policies, or API
//! token: the identity provider is always the instance's Noite ID
//! (`https://id.<base>`), and protection is a per-project switch in
//! `project_protection`. The routes the stock `void` CLI and operator
//! tooling call keep their wire shapes, with the Cloudflare-specific fields
//! reported honestly (no configured policies/token, no public-request
//! queue, no scan gate). The audience is always the project id.

use std::collections::HashMap;

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::{
    authority::{self, Access, AuditEntry, Scope},
    models::App,
    void::protection::{self, ProjectProtection},
    AppState,
};

use super::{
    err,
    operator_core::{
        dry_run, err_json, invalid_argument, ok_json, pagination, preview, OperatorAuth,
        OperatorBody,
    },
    projects::app_scoped,
};

const NOT_A_CLOUDFLARE_PLATFORM: &str = "Noite ID is always enabled for project protection; Cloudflare Access identity providers, policies, and API tokens are not used. Protect individual projects with `void project zero-trust protect` or `/api/v1/projects/{id}/protection`.";

fn platform_configuration() -> Value {
    json!({
        "status": "ready",
        "enabled": true,
        "provider": "noite-id",
        "identityProviderIds": [],
        "policyIds": [],
        "protectNewProjects": false,
        "publicApproval": "project",
        "tokenConfigured": false,
    })
}

fn project_json(app: &App, settings: &ProjectProtection) -> Value {
    json!({
        "id": app.id,
        "slug": app.slug,
        "desired_protected": settings.protected,
        "effective_protected": settings.protected,
        "state": if settings.protected { "protected" } else { "public" },
        "last_error": Value::Null,
        "allowed_groups": settings.allowed_groups,
        "audience": app.id,
    })
}

fn status_value(app: &App, settings: &ProjectProtection) -> Value {
    json!({
        "available": true,
        "platformStatus": "ready",
        "protectNewProjects": false,
        "publicApproval": "project",
        "identityProvider": "noite-id",
        "project": project_json(app, settings),
        "publicRequest": Value::Null,
        "lastBypass": Value::Null,
    })
}

async fn audit(
    pool: &SqlitePool,
    access: &Access,
    action: &str,
    project_id: Option<&str>,
    outcome: &str,
) {
    if let Err(error) = authority::write_audit(
        pool,
        &AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: action.to_string(),
            project_id: project_id.map(str::to_string),
            target_id: None,
            sha: None,
            scopes: access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
    {
        tracing::warn!(%error, action, "zero trust audit write failed");
    }
}

async fn push_after_change(state: &AppState, app_id: &str) -> Result<(), ()> {
    if let Err(error) =
        crate::edge::edge_table::purge_edge_isr(&state.config, app_id, true, &[]).await
    {
        tracing::warn!(%error, project = %app_id, "edge ISR purge after zero trust change failed");
        return Err(());
    }
    match crate::edge::edge_table::push_routes(&state.pool, &state.config).await {
        Ok(crate::edge::edge_table::Pushed::Accepted) => Ok(()),
        Ok(other) => {
            tracing::warn!(?other, project = %app_id, "edge route push after zero trust change failed");
            Err(())
        }
        Err(error) => {
            tracing::warn!(%error, project = %app_id, "edge route push after zero trust change failed");
            Err(())
        }
    }
}

#[allow(clippy::result_large_err)]
fn parse_project_body(body: &Value) -> Result<(bool, Option<Vec<String>>), Response> {
    let protected = body
        .get("protected")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            err(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "protected must be a boolean".to_string(),
            )
        })?;
    let groups_value = body
        .get("allowedGroups")
        .or_else(|| body.get("allowed_groups"));
    let groups = match groups_value {
        None => None,
        Some(value) => {
            let Some(items) = value.as_array() else {
                return Err(err(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "allowedGroups must be an array of group ids".to_string(),
                ));
            };
            let mut raw = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err(err(
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        "allowedGroups must be an array of group ids".to_string(),
                    ));
                };
                raw.push(text.to_string());
            }
            let normalized = protection::normalize_groups(&raw)
                .map_err(|message| err(StatusCode::BAD_REQUEST, "invalid_request", message))?;
            Some(normalized)
        }
    };
    Ok((protected, groups))
}

/// `GET /projects/{id}/zero-trust`
pub async fn project_status_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(response) => return response,
    };
    if let Err(error) = protection::apply_schema(&state.pool).await {
        tracing::error!(%error, "zero trust schema ensure failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "authority unavailable".into(),
        );
    }
    match protection::get(&state.pool, &app.id).await {
        Ok(settings) => (StatusCode::OK, Json(status_value(&app, &settings))).into_response(),
        Err(error) => {
            tracing::error!(%error, "project protection read failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            )
        }
    }
}

/// `PUT /projects/{id}/zero-trust` `{ protected: bool }`
pub async fn project_put_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(response) => return response,
    };
    let (protected, groups) = match parse_project_body(&body) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    if let Err(error) = protection::apply_schema(&state.pool).await {
        tracing::error!(%error, "zero trust schema ensure failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "authority unavailable".into(),
        );
    }
    let previous = match protection::get(&state.pool, &app.id).await {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, "project protection read failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
    };
    let mut settings = previous.clone();
    settings.protected = protected;
    if let Some(groups) = groups {
        settings.allowed_groups = groups;
    }
    let outcome = match protection::set_with_edge(&state, &app.id, &previous, &settings).await {
        Ok(()) => "ok",
        Err(protection::SetProtectionError::Db(error)) => {
            tracing::error!(%error, "project protection write failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
        Err(protection::SetProtectionError::Edge) => "edge_push_failed",
    };
    audit(
        &state.pool,
        &access,
        "project.zero_trust",
        Some(&app.id),
        outcome,
    )
    .await;
    if outcome != "ok" {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "edge route update failed".into(),
        );
    }
    (StatusCode::OK, Json(status_value(&app, &settings))).into_response()
}

/// `POST /projects/{id}/zero-trust/reconcile`: protection state is read from
/// SQLite per request, so there is no Cloudflare application to repair; the
/// handler refreshes the edge table and returns the current state.
pub async fn project_reconcile_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(response) => return response,
    };
    if let Err(error) = protection::apply_schema(&state.pool).await {
        tracing::error!(%error, "zero trust schema ensure failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "authority unavailable".into(),
        );
    }
    let settings = match protection::get(&state.pool, &app.id).await {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, "project protection read failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
    };
    let pushed = push_after_change(&state, &app.id).await;
    audit(
        &state.pool,
        &access,
        "project.zero_trust.reconcile",
        Some(&app.id),
        if pushed.is_ok() {
            "ok"
        } else {
            "edge_push_failed"
        },
    )
    .await;
    if pushed.is_err() {
        return err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "edge route update failed".into(),
        );
    }
    (StatusCode::OK, Json(status_value(&app, &settings))).into_response()
}

/// `POST /projects/{id}/zero-trust/public-request/bypass`: Noite has no
/// security-scan gate on making a project public, so there is never a
/// public request to bypass.
pub async fn project_bypass_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(response) => return response,
    };
    err(
        StatusCode::CONFLICT,
        "no public request",
        format!(
            "project {} has no public request to bypass; Noite does not gate making a project public behind a security scan",
            app.slug
        ),
    )
}

// --- Operator surface (`/operator/v1/zero-trust*`) -------------------------

async fn operator_counts(state: &AppState) -> sqlx::Result<Value> {
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app")
        .fetch_one(&state.pool)
        .await?;
    let protected: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM project_protection p JOIN app a ON a.id = p.app_id \
         WHERE p.protected != 0",
    )
    .fetch_one(&state.pool)
    .await?;
    Ok(json!({
        "projects": total,
        "protected": protected,
        "public": (total - protected).max(0),
        "waiting": 0,
        "protectedProjects": protected,
        "publicProjects": (total - protected).max(0),
        "waitingProjects": 0,
        "publicRequests": 0,
    }))
}

/// `GET /operator/v1/zero-trust`
pub(crate) async fn operator_status(State(state): State<AppState>) -> Response {
    if let Err(error) = protection::apply_schema(&state.pool).await {
        tracing::error!(%error, "zero trust schema ensure failed");
        return err_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The operator request failed. Inspect platform events before retrying a mutation.",
        );
    }
    match operator_counts(&state).await {
        Ok(counts) => ok_json(json!({
            "available": true,
            "configuration": platform_configuration(),
            "counts": counts,
            "identityProvider": "noite-id",
            "note": "Noite ID is always enabled; protection is per project and Cloudflare Access policies/tokens do not apply.",
        })),
        Err(error) => {
            tracing::error!(%error, "zero trust operator status failed");
            err_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "The operator request failed. Inspect platform events before retrying a mutation.",
            )
        }
    }
}

/// `GET /operator/v1/zero-trust/public-requests`: no public-request queue
/// exists on Noite, so the list is always empty.
pub(crate) async fn operator_public_requests(
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let page = match pagination(&query) {
        Ok(page) => page,
        Err(response) => return response,
    };
    ok_json(json!({
        "requests": [],
        "page": page.page,
        "limit": page.limit,
        "total": 0,
        "totalPages": 1,
    }))
}

/// `POST /operator/v1/zero-trust/configure`: Cloudflare Access organization
/// settings do not exist on Noite. Answer a structured refusal instead of a
/// stub 501; project protection is changed per project.
pub(crate) async fn operator_configure(
    Extension(_auth): Extension<OperatorAuth>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    if dry_run(&body.0) {
        return err_json(
            StatusCode::BAD_REQUEST,
            "invalid_zero_trust_configuration",
            NOT_A_CLOUDFLARE_PLATFORM,
        );
    }
    err_json(
        StatusCode::BAD_REQUEST,
        "invalid_zero_trust_configuration",
        NOT_A_CLOUDFLARE_PLATFORM,
    )
}

/// `POST /operator/v1/zero-trust/reconcile`: every project's protection is
/// live in SQLite and the edge routes are rebuilt from it; refresh the
/// routes and report the ready status.
pub(crate) async fn operator_reconcile(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    if let Err(error) = crate::edge::edge_table::push_routes(&state.pool, &state.config).await {
        tracing::warn!(%error, "operator zero trust reconcile route push failed");
    }
    let config = platform_configuration();
    let counts = match operator_counts(&state).await {
        Ok(counts) => counts,
        Err(error) => {
            tracing::error!(%error, "zero trust reconcile counts failed");
            return err_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "The operator request failed. Inspect platform events before retrying a mutation.",
            );
        }
    };
    if dry_run(&body.0) {
        return ok_json(preview(
            "zeroTrust.reconcile",
            json!({"provider": "noite-id"}),
            json!({"configuration": config, "counts": counts}),
        ));
    }
    super::operator_core::authority_audit(
        &state.pool,
        &auth,
        "operator.zeroTrust.reconcile",
        None,
        None,
        None,
        "ok",
    )
    .await;
    ok_json(json!({
        "ok": true,
        "action": "zeroTrust.reconcile",
        "configuration": config,
        "counts": counts,
        "reconciled": true,
    }))
}

/// `POST /operator/v1/zero-trust/disable`: Noite ID cannot be disabled and
/// there are no Cloudflare Access applications to remove.
pub(crate) async fn operator_disable(
    Extension(_auth): Extension<OperatorAuth>,
    Extension(_body): Extension<OperatorBody>,
) -> Response {
    err_json(
        StatusCode::CONFLICT,
        "conflict",
        "Noite ID project protection is always available and there is no Cloudflare Access configuration to disable. Make a project public with `void platform zero-trust project-public <project-id>`.",
    )
}

fn operator_project_not_found() -> Response {
    err_json(StatusCode::NOT_FOUND, "operator_error", "Project not found")
}

/// `GET /operator/v1/zero-trust/projects/{id}`
pub(crate) async fn operator_project_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let app = match crate::db::get_app(&state.pool, id.trim()).await {
        Ok(Some(app)) => app,
        Ok(None) => return operator_project_not_found(),
        Err(error) => {
            tracing::error!(%error, "operator zero trust project lookup failed");
            return err_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "The operator request failed. Inspect platform events before retrying a mutation.",
            );
        }
    };
    if let Err(error) = protection::apply_schema(&state.pool).await {
        tracing::error!(%error, "zero trust schema ensure failed");
        return err_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The operator request failed. Inspect platform events before retrying a mutation.",
        );
    }
    match protection::get(&state.pool, &app.id).await {
        Ok(settings) => ok_json(status_value(&app, &settings)),
        Err(error) => {
            tracing::error!(%error, "operator zero trust project read failed");
            err_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "The operator request failed. Inspect platform events before retrying a mutation.",
            )
        }
    }
}

/// `POST /operator/v1/zero-trust/projects/{id}` `{protected: bool}`
pub(crate) async fn operator_project_set(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    let Some(protected) = body.0.get("protected").and_then(Value::as_bool) else {
        return invalid_argument("protected must be a boolean.");
    };
    let groups = match body
        .0
        .get("allowedGroups")
        .or_else(|| body.0.get("allowed_groups"))
    {
        None => None,
        Some(value) => {
            let Some(items) = value.as_array() else {
                return invalid_argument("allowedGroups must be an array of group ids.");
            };
            let mut raw = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str() else {
                    return invalid_argument("allowedGroups must be an array of group ids.");
                };
                raw.push(text.to_string());
            }
            match protection::normalize_groups(&raw) {
                Ok(groups) => Some(groups),
                Err(message) => return invalid_argument(message),
            }
        }
    };
    let app = match crate::db::get_app(&state.pool, id.trim()).await {
        Ok(Some(app)) => app,
        Ok(None) => return operator_project_not_found(),
        Err(error) => {
            tracing::error!(%error, "operator zero trust project lookup failed");
            return err_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "The operator request failed. Inspect platform events before retrying a mutation.",
            );
        }
    };
    if let Err(error) = protection::apply_schema(&state.pool).await {
        tracing::error!(%error, "zero trust schema ensure failed");
        return err_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The operator request failed. Inspect platform events before retrying a mutation.",
        );
    }
    let previous = match protection::get(&state.pool, &app.id).await {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, "operator zero trust project read failed");
            return err_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "The operator request failed. Inspect platform events before retrying a mutation.",
            );
        }
    };
    let mut settings = previous.clone();
    if let Some(groups) = &groups {
        settings.allowed_groups = groups.clone();
    }
    let before = settings.protected;
    settings.protected = protected;
    if dry_run(&body.0) {
        return ok_json(preview(
            "zeroTrust.project.set",
            json!({"id": app.id, "slug": app.slug, "protected": protected}),
            json!({
                "project": project_json(&app, &settings),
                "previous_protected": before,
                "publicRequest": Value::Null,
            }),
        ));
    }
    let outcome = match protection::set_with_edge(&state, &app.id, &previous, &settings).await {
        Ok(()) => "ok",
        Err(protection::SetProtectionError::Db(error)) => {
            tracing::error!(%error, "operator zero trust project write failed");
            return err_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "The operator request failed. Inspect platform events before retrying a mutation.",
            );
        }
        Err(protection::SetProtectionError::Edge) => "edge_push_failed",
    };
    super::operator_core::authority_audit(
        &state.pool,
        &auth,
        "operator.zeroTrust.project.set",
        Some(&app.id),
        None,
        None,
        outcome,
    )
    .await;
    audit(
        &state.pool,
        &auth.access,
        "project.zero_trust",
        Some(&app.id),
        outcome,
    )
    .await;
    if outcome != "ok" {
        return err_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The operator request failed. Inspect platform events before retrying a mutation.",
        );
    }
    ok_json(status_value(&app, &settings))
}

/// `POST /operator/v1/zero-trust/projects/{id}/reconcile`
pub(crate) async fn operator_project_reconcile(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
    Path(id): Path<String>,
    Extension(body): Extension<OperatorBody>,
) -> Response {
    let app = match crate::db::get_app(&state.pool, id.trim()).await {
        Ok(Some(app)) => app,
        Ok(None) => return operator_project_not_found(),
        Err(error) => {
            tracing::error!(%error, "operator zero trust project lookup failed");
            return err_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "The operator request failed. Inspect platform events before retrying a mutation.",
            );
        }
    };
    if let Err(error) = protection::apply_schema(&state.pool).await {
        tracing::error!(%error, "zero trust schema ensure failed");
        return err_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The operator request failed. Inspect platform events before retrying a mutation.",
        );
    }
    let settings = match protection::get(&state.pool, &app.id).await {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, "operator zero trust project read failed");
            return err_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "The operator request failed. Inspect platform events before retrying a mutation.",
            );
        }
    };
    if dry_run(&body.0) {
        return ok_json(preview(
            "zeroTrust.project.reconcile",
            json!({"id": app.id, "slug": app.slug}),
            json!({"project": project_json(&app, &settings)}),
        ));
    }
    let pushed = push_after_change(&state, &app.id).await;
    let outcome = if pushed.is_ok() {
        "ok"
    } else {
        "edge_push_failed"
    };
    super::operator_core::authority_audit(
        &state.pool,
        &auth,
        "operator.zeroTrust.project.reconcile",
        Some(&app.id),
        None,
        None,
        outcome,
    )
    .await;
    audit(
        &state.pool,
        &auth.access,
        "project.zero_trust.reconcile",
        Some(&app.id),
        outcome,
    )
    .await;
    if pushed.is_err() {
        return err_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The operator request failed. Inspect platform events before retrying a mutation.",
        );
    }
    ok_json(status_value(&app, &settings))
}
