//! Console support endpoints on `/api/v1`: instance facts, instance members,
//! and project CI tokens (the `void project token` family).
//!
//! Members and token management require an instance-scoped human grant.
//! Project tokens reuse the Void-layer mint/scope/expiry helpers in
//! [`super::super::void_platform::auth`]; there is no second token system.

use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};

use super::auth::no_store;
use crate::api_error::ApiError;
use crate::authority::{self, Access, AuditEntry, Resource, Scope};
use crate::models::now_iso;
use crate::AppState;

use crate::service::projects::resolve_scoped_project;

fn internal(e: impl std::fmt::Display) -> ApiError {
    tracing::warn!(error = %e, "console API datastore failure");
    ApiError::internal("internal error")
}

// ---------------------------------------------------------------------------
// GET /api/v1/instance
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct InstanceAiView {
    pub enabled: bool,
    pub upstream_host: String,
    pub aliases: usize,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct InstanceEmailView {
    pub enabled: bool,
    pub domain: String,
    pub recipients: String,
    pub monthly_limit: u32,
    pub minute_limit: u32,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct InstanceIdentityView {
    pub issuer: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct InstanceView {
    pub version: String,
    pub cello_version: String,
    pub platform_version: String,
    pub schema_version: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    pub base_domain: String,
    pub started_at: String,
    pub projects: i64,
    pub tenancy: String,
    pub ai: InstanceAiView,
    pub email: InstanceEmailView,
    pub identity: InstanceIdentityView,
}

pub async fn get_instance(state: &AppState) -> Result<InstanceView, ApiError> {
    let projects: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app")
        .fetch_one(&state.pool)
        .await
        .map_err(internal)?;
    let cello_version = crate::sandbox::engine::manifest::boot::report()
        .map(|report| report.cello_version.clone())
        .unwrap_or_else(crate::telemetry::telemetry_report::cello_version);
    let channel = std::env::var("NOITE_CHANNEL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let proxy = &state.config.void_proxy;
    let ai_enabled = proxy.ai_enabled();
    let upstream_host = if ai_enabled {
        reqwest::Url::parse(&proxy.ai_base_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let aliases =
        serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&proxy.ai_models)
            .map(|map| map.len())
            .unwrap_or(0);
    Ok(InstanceView {
        version: crate::telemetry::telemetry_report::build_version(),
        cello_version,
        platform_version: super::super::void_platform::discovery::PLATFORM_VERSION.to_string(),
        schema_version: crate::schema_version::SCHEMA_VERSION,
        channel,
        base_domain: state.config.base_domain.clone(),
        started_at: state
            .started_at
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        projects,
        tenancy: state.config.tenancy.as_str().to_string(),
        ai: InstanceAiView {
            enabled: ai_enabled,
            upstream_host,
            aliases,
        },
        email: InstanceEmailView {
            enabled: proxy.email_enabled(),
            domain: proxy.email_domain.clone(),
            recipients: proxy.email_recipients.as_str().to_string(),
            monthly_limit: proxy.email_monthly_limit,
            minute_limit: proxy.email_minute_limit,
        },
        identity: InstanceIdentityView {
            issuer: state.config.public_identity_origin(),
        },
    })
}

// ---------------------------------------------------------------------------
// GET /api/v1/me
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct MePrincipalView {
    pub id: String,
    pub name: Option<String>,
    pub admin: bool,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct MeIdentityView {
    pub sub: String,
    pub email: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct MeView {
    pub principal: MePrincipalView,
    pub identity: Option<MeIdentityView>,
    pub scopes: Vec<String>,
}

fn me_json(status: StatusCode, body: serde_json::Value) -> Response {
    let mut res = (status, Json(body)).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn unauthorized_me() -> Response {
    let mut res = me_json(
        StatusCode::UNAUTHORIZED,
        serde_json::json!({
            "code": "unauthorized",
            "message": "Valid runner grant required",
        }),
    );
    res.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Bearer realm=\"noite\""),
    );
    res
}

async fn me_response(
    state: &AppState,
    principal_id: &str,
    scopes: Vec<String>,
    admin: bool,
) -> Result<Json<MeView>, ApiError> {
    let display: Option<String> = sqlx::query_scalar("SELECT display FROM principal WHERE id = ?")
        .bind(principal_id)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal)?;
    let name = display.and_then(|value| {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_string())
    });
    let identity = authority::operator::identity_for_principal(&state.pool, principal_id)
        .await
        .map_err(internal)?
        .map(|linked| MeIdentityView {
            sub: linked.sub,
            email: linked.email,
            name: linked.name,
        });
    Ok(Json(MeView {
        principal: MePrincipalView {
            id: principal_id.to_string(),
            name,
            admin,
        },
        identity,
        scopes,
    }))
}

/// `GET /api/v1/me`: the authenticated principal, its linked Noite ID user
/// and the instance scopes of the presented credential. Accepts either an
/// instance grant bearer or a runner session cookie; project-scoped grants
/// and project tokens are refused like other human-only routes.
#[utoipa::path(
    get,
    path = "/api/v1/me",
    responses(
        (status = 200, description = "Authenticated principal identity", body = MeView),
        (status = 401, description = "No live grant or runner session"),
        (status = 403, description = "Project token or project-scoped grant")
    ),
    security(("grant" = []))
)]
pub(crate) async fn me_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if headers.contains_key(header::AUTHORIZATION) {
        let Some(token) = super::bearer(&headers) else {
            return unauthorized_me();
        };
        let access = match authority::authenticate(&state.pool, token).await {
            Ok(Some(access)) => access,
            Ok(None) => return unauthorized_me(),
            Err(e) => {
                tracing::error!(error = %e, "runner grant lookup failed");
                return me_json(
                    StatusCode::SERVICE_UNAVAILABLE,
                    serde_json::json!({
                        "code": "authority_unavailable",
                        "message": "Runner authority unavailable",
                    }),
                );
            }
        };
        if access.resource != Resource::Instance {
            return me_json(
                StatusCode::FORBIDDEN,
                serde_json::json!({
                    "code": "forbidden",
                    "message": "project tokens need a human login grant",
                }),
            );
        }
        match authority::is_project_token(&state.pool, &access.grant_id).await {
            Ok(true) => {
                return me_json(
                    StatusCode::FORBIDDEN,
                    serde_json::json!({
                        "code": "forbidden",
                        "message": "project tokens need a human login grant",
                    }),
                );
            }
            Ok(false) => {}
            Err(e) => {
                tracing::error!(error = %e, "project token lookup failed");
                return me_json(
                    StatusCode::SERVICE_UNAVAILABLE,
                    serde_json::json!({
                        "code": "authority_unavailable",
                        "message": "Runner authority unavailable",
                    }),
                );
            }
        }
        let admin = access.allows(Scope::InstanceAdmin, None, None);
        let scopes = access
            .scopes
            .iter()
            .map(|scope| scope.as_str().to_string())
            .collect::<Vec<_>>();
        return match me_response(&state, &access.principal_id, scopes, admin).await {
            Ok(Json(view)) => no_store(Json(view).into_response()),
            Err(error) => error.into_response(),
        };
    }
    let Some(token) = crate::api::v1::auth::session_token_from(&headers) else {
        return unauthorized_me();
    };
    let info = match authority::load_session(&state.pool, &token).await {
        Ok(Some(info)) => info,
        Ok(None) => return unauthorized_me(),
        Err(e) => {
            tracing::error!(error = %e, "runner session lookup failed");
            return me_json(
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({
                    "code": "authority_unavailable",
                    "message": "Runner authority unavailable",
                }),
            );
        }
    };
    let held = match authority::held_access(&state.pool, &info.principal_id).await {
        Ok(held) => held,
        Err(e) => {
            tracing::error!(error = %e, "held access lookup failed");
            return me_json(
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({
                    "code": "authority_unavailable",
                    "message": "Runner authority unavailable",
                }),
            );
        }
    };
    let instance_held: Vec<&Access> = held
        .iter()
        .filter(|access| matches!(access.resource, Resource::Instance))
        .collect();
    let admin = instance_held
        .iter()
        .any(|access| access.allows(Scope::InstanceAdmin, None, None));
    let mut scopes: Vec<String> = instance_held
        .iter()
        .flat_map(|access| access.scopes.iter().map(|scope| scope.as_str().to_string()))
        .collect();
    scopes.sort();
    scopes.dedup();
    match me_response(&state, &info.principal_id, scopes, admin).await {
        Ok(Json(view)) => no_store(Json(view).into_response()),
        Err(error) => error.into_response(),
    }
}

// ---------------------------------------------------------------------------
// Members
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MemberView {
    pub principal_id: String,
    pub kind: String,
    pub display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    pub scopes: Vec<String>,
    pub resource: String,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<String>,
    pub disabled: bool,
    #[serde(rename = "self")]
    pub is_self: bool,
}

fn require_instance_admin(access: &Access) -> Result<(), ApiError> {
    if matches!(access.resource, Resource::Instance)
        && access.allows(Scope::InstanceAdmin, None, None)
    {
        Ok(())
    } else {
        Err(ApiError::forbidden("instance admin required"))
    }
}

fn resource_label(
    resource_type: &str,
    project_id: Option<&str>,
    target_id: Option<&str>,
) -> String {
    match resource_type {
        "project" => format!("project:{}", project_id.unwrap_or_default()),
        "target" => format!(
            "target:{}:{}",
            project_id.unwrap_or_default(),
            target_id.unwrap_or_default()
        ),
        _ => "instance".to_string(),
    }
}

/// Live holdings of one principal: deduplicated scope names plus the
/// preferred resource label (instance > project > target).
async fn member_holdings(
    pool: &sqlx::SqlitePool,
    principal_id: &str,
    now: &str,
) -> Result<(Vec<String>, String), ApiError> {
    let grants: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT scopes, resource_type, project_id, target_id FROM grant \
         WHERE principal_id = ? AND revoked_at IS NULL \
         AND (expires_at IS NULL OR expires_at > ?)",
    )
    .bind(principal_id)
    .bind(now)
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    let entitlements: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT scopes, resource_type, project_id, target_id FROM entitlement \
         WHERE principal_id = ? AND revoked_at IS NULL",
    )
    .bind(principal_id)
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    let mut scopes: Vec<String> = Vec::new();
    let mut resource: Option<(u8, String)> = None;
    for (scopes_json, resource_type, project_id, target_id) in
        grants.into_iter().chain(entitlements)
    {
        for scope in authority::parse_scopes(&scopes_json) {
            let name = scope.as_str().to_string();
            if !scopes.contains(&name) {
                scopes.push(name);
            }
        }
        let priority = match resource_type.as_str() {
            "instance" => 0,
            "project" => 1,
            _ => 2,
        };
        let label = resource_label(&resource_type, project_id.as_deref(), target_id.as_deref());
        if resource.as_ref().is_none_or(|(best, best_label)| {
            priority < *best || (priority == *best && label < *best_label)
        }) {
            resource = Some((priority, label));
        }
    }
    scopes.sort();
    Ok((
        scopes,
        resource
            .map(|(_, label)| label)
            .unwrap_or_else(|| "instance".to_string()),
    ))
}

pub async fn list_members(state: &AppState, access: &Access) -> Result<Vec<MemberView>, ApiError> {
    require_instance_admin(access)?;
    let now = now_iso();
    let rows: Vec<(String, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, kind, display, created_at, disabled_at FROM principal \
         ORDER BY created_at ASC, id ASC",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;
    let mut members = Vec::with_capacity(rows.len());
    for (principal_id, kind, display, created_at, disabled_at) in rows {
        let (scopes, resource) = member_holdings(&state.pool, &principal_id, &now).await?;
        let last_seen_at: Option<String> =
            sqlx::query_scalar("SELECT MAX(last_seen_at) FROM auth_session WHERE principal_id = ?")
                .bind(&principal_id)
                .fetch_one(&state.pool)
                .await
                .map_err(internal)?;
        let display = display.trim();
        let display_name = if display.is_empty() {
            principal_id.clone()
        } else {
            display.to_string()
        };
        let email = display.contains('@').then(|| display.to_string());
        members.push(MemberView {
            is_self: principal_id == access.principal_id,
            principal_id,
            kind,
            display_name,
            email,
            scopes,
            resource,
            created_at,
            last_seen_at,
            disabled: disabled_at.is_some(),
        });
    }
    Ok(members)
}

fn scopes_have_admin(scopes_json: &str) -> bool {
    authority::parse_scopes(scopes_json).contains(&Scope::InstanceAdmin)
}

async fn holds_instance_admin(
    conn: &mut sqlx::SqliteConnection,
    principal_id: &str,
    now: &str,
) -> sqlx::Result<bool> {
    let standing: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT kind, disabled_at FROM principal WHERE id = ?")
            .bind(principal_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((kind, disabled_at)) = standing else {
        return Ok(false);
    };
    if kind != "operator" || disabled_at.is_some() {
        return Ok(false);
    }
    let entitlements: Vec<(String,)> = sqlx::query_as(
        "SELECT scopes FROM entitlement WHERE principal_id = ? \
         AND revoked_at IS NULL AND resource_type = 'instance'",
    )
    .bind(principal_id)
    .fetch_all(&mut *conn)
    .await?;
    if entitlements
        .iter()
        .any(|(scopes,)| scopes_have_admin(scopes))
    {
        return Ok(true);
    }
    let grants: Vec<(String, String)> = sqlx::query_as(
        "SELECT scopes, label FROM grant WHERE principal_id = ? \
         AND revoked_at IS NULL AND resource_type = 'instance' \
         AND (expires_at IS NULL OR expires_at > ?)",
    )
    .bind(principal_id)
    .bind(now)
    .fetch_all(&mut *conn)
    .await?;
    Ok(grants.into_iter().any(|(scopes, label)| {
        label != super::super::void_platform::operator_core::OPERATOR_SESSION_LABEL
            && scopes_have_admin(&scopes)
    }))
}

/// Re-check the caller's own admin grant and enabled principal inside the
/// `BEGIN IMMEDIATE` mutation transaction, so a grant revoked or principal
/// disabled between bearer auth and the lock cannot disable anyone.
async fn caller_admin_active(
    conn: &mut sqlx::SqliteConnection,
    access: &Access,
    now: &str,
) -> sqlx::Result<bool> {
    let principal: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT kind, disabled_at FROM principal WHERE id = ?")
            .bind(&access.principal_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((kind, disabled_at)) = principal else {
        return Ok(false);
    };
    if kind != "operator" || disabled_at.is_some() {
        return Ok(false);
    }
    if access.grant_id.is_empty() {
        return holds_instance_admin(conn, &access.principal_id, now).await;
    }
    type CallerGrant = (String, String, String, Option<String>, Option<String>);
    let row: Option<CallerGrant> = sqlx::query_as(
        "SELECT principal_id, scopes, resource_type, revoked_at, expires_at \
         FROM grant WHERE id = ?",
    )
    .bind(&access.grant_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.is_some_and(
        |(principal_id, scopes, resource_type, revoked_at, expires_at)| {
            principal_id == access.principal_id
                && resource_type == "instance"
                && revoked_at.is_none()
                && expires_at.as_deref().is_none_or(|expires| expires > now)
                && scopes_have_admin(&scopes)
        },
    ))
}

async fn active_admin_ids(
    conn: &mut sqlx::SqliteConnection,
    now: &str,
) -> sqlx::Result<Vec<String>> {
    use std::collections::HashSet;
    let mut ids = HashSet::new();
    let entitlements: Vec<(String, String)> = sqlx::query_as(
        "SELECT e.principal_id, e.scopes FROM entitlement e \
         JOIN principal p ON p.id = e.principal_id \
         WHERE e.revoked_at IS NULL AND e.resource_type = 'instance' \
         AND p.disabled_at IS NULL AND p.kind = 'operator'",
    )
    .fetch_all(&mut *conn)
    .await?;
    for (principal_id, scopes) in entitlements {
        if scopes_have_admin(&scopes) {
            ids.insert(principal_id);
        }
    }
    let grants: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT g.principal_id, g.scopes, g.label FROM grant g \
         JOIN principal p ON p.id = g.principal_id \
         WHERE g.revoked_at IS NULL AND g.resource_type = 'instance' \
         AND (g.expires_at IS NULL OR g.expires_at > ?) \
         AND p.disabled_at IS NULL AND p.kind = 'operator'",
    )
    .bind(now)
    .fetch_all(&mut *conn)
    .await?;
    for (principal_id, scopes, label) in grants {
        if label != super::super::void_platform::operator_core::OPERATOR_SESSION_LABEL
            && scopes_have_admin(&scopes)
        {
            ids.insert(principal_id);
        }
    }
    let mut out: Vec<String> = ids.into_iter().collect();
    out.sort();
    Ok(out)
}

pub async fn disable_member(
    state: &AppState,
    access: &Access,
    principal_id: &str,
) -> Result<(), ApiError> {
    require_instance_admin(access)?;
    let principal_id = principal_id.trim();
    if principal_id.is_empty() {
        return Err(ApiError::not_found("member not found"));
    }
    if principal_id == access.principal_id {
        return Err(ApiError::conflict_code(
            "self",
            "cannot disable your own account",
        ));
    }
    let _guard = authority::ADMIN_MUTATE.lock().await;
    let mut tx = authority::begin_immediate(&state.pool)
        .await
        .map_err(internal)?;
    let now = now_iso();
    if !caller_admin_active(&mut tx, access, &now)
        .await
        .map_err(internal)?
    {
        let _ = tx.rollback().await;
        return Err(ApiError::forbidden("instance admin required"));
    }
    if principal_id == access.principal_id {
        let _ = tx.rollback().await;
        return Err(ApiError::conflict_code(
            "self",
            "cannot disable your own account",
        ));
    }
    let existing: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT kind, disabled_at FROM principal WHERE id = ?")
            .bind(principal_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(internal)?;
    let Some((_kind, disabled_at)) = existing else {
        let _ = tx.rollback().await;
        return Err(ApiError::not_found("member not found"));
    };
    if holds_instance_admin(&mut tx, principal_id, &now)
        .await
        .map_err(internal)?
    {
        let admins = active_admin_ids(&mut tx, &now).await.map_err(internal)?;
        if !admins.iter().any(|id| id != principal_id) {
            let _ = tx.rollback().await;
            return Err(ApiError::conflict_code(
                "last_admin",
                "cannot disable the last active administrator",
            ));
        }
    }
    if disabled_at.is_none() {
        authority::disable_principal(&mut tx, &access.principal_id, principal_id)
            .await
            .map_err(internal)?;
    } else {
        authority::revoke_principal_grants(&mut tx, principal_id)
            .await
            .map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    state.state_sync.mark_dirty();
    Ok(())
}

// ---------------------------------------------------------------------------
// Project tokens
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectTokenView {
    pub id: String,
    pub name: String,
    pub scopes: Vec<String>,
    pub created_at: String,
    pub expires_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreatedProjectTokenView {
    pub id: String,
    pub name: String,
    pub scopes: Vec<String>,
    pub created_at: String,
    pub expires_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<String>,
    pub token: String,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateProjectTokenBody {
    #[serde(default)]
    pub name: Option<String>,
    pub expires_in_days: i64,
}

fn require_token_instance(access: &Access) -> Result<(), ApiError> {
    if matches!(access.resource, Resource::Instance) {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "project tokens need a human login grant",
        ))
    }
}

async fn audit_token(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &str,
    project_id: &str,
    target_id: Option<&str>,
    outcome: &str,
) {
    if let Err(e) = authority::write_audit(
        pool,
        &AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: action.to_string(),
            project_id: Some(project_id.to_string()),
            target_id: target_id.map(str::to_string),
            sha: None,
            scopes: access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
    {
        tracing::warn!(error = %format!("{e:#}"), action, "token audit append failed");
    }
}

async fn resolve_token_project(
    state: &AppState,
    access: &Access,
    project: &str,
    action: &'static str,
    allow: impl FnOnce(&Access, &str) -> bool,
) -> Result<crate::models::App, ApiError> {
    require_token_instance(access)?;
    let mut denied_project: Option<String> = None;
    let result =
        resolve_scoped_project(&state.pool, access, project.trim(), |access, canonical| {
            if allow(access, canonical) {
                Ok(())
            } else {
                denied_project = Some(canonical.to_string());
                Err(ApiError::forbidden("grant does not allow this operation"))
            }
        })
        .await;
    match result {
        Ok(app) => Ok(app),
        Err(ApiError::Forbidden(message)) => {
            if let Some(project_id) = denied_project {
                audit_token(&state.pool, access, action, &project_id, None, "refused").await;
            }
            Err(ApiError::forbidden(message))
        }
        Err(error) => Err(error),
    }
}

pub async fn list_project_tokens(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<Vec<ProjectTokenView>, ApiError> {
    let app = resolve_token_project(state, access, project, "void.token.list", |access, id| {
        access.allows(Scope::ProjectRead, Some(id), None)
            || access.allows(Scope::ProjectDeploy, Some(id), None)
    })
    .await?;
    let token_ids = authority::project_token_ids(&state.pool, &access.principal_id)
        .await
        .map_err(internal)?;
    let now = now_iso();
    let grants = authority::list_grants(&state.pool, Some(&access.principal_id))
        .await
        .map_err(internal)?;
    let mut out = Vec::new();
    for grant in grants {
        if !token_ids.contains(&grant.id)
            || grant.kind != authority::grants::GrantKind::Bearer
            || grant.resource
                != (Resource::Project {
                    project_id: app.id.clone(),
                })
            || grant.revoked_at.is_some()
            || grant
                .expires_at
                .as_deref()
                .is_some_and(|expires| expires <= now.as_str())
        {
            continue;
        }
        let last_used_at: Option<String> =
            sqlx::query_scalar("SELECT MAX(ts) FROM audit_log WHERE grant_id = ?")
                .bind(&grant.id)
                .fetch_one(&state.pool)
                .await
                .map_err(internal)?;
        out.push(ProjectTokenView {
            id: grant.id,
            name: grant.label,
            scopes: grant
                .scopes
                .iter()
                .map(|scope| scope.as_str().to_string())
                .collect(),
            created_at: grant.created_at,
            expires_at: grant.expires_at.unwrap_or_default(),
            last_used_at,
        });
    }
    Ok(out)
}

pub async fn create_project_token(
    state: &AppState,
    access: &Access,
    project: &str,
    body: CreateProjectTokenBody,
) -> Result<CreatedProjectTokenView, ApiError> {
    let app = resolve_token_project(state, access, project, "void.token.create", |access, id| {
        access.allows(Scope::ProjectDeploy, Some(id), None)
    })
    .await?;
    if !(1..=90).contains(&body.expires_in_days) {
        audit_token(
            &state.pool,
            access,
            "void.token.create",
            &app.id,
            None,
            "refused",
        )
        .await;
        return Err(ApiError::bad("expiresInDays must be between 1 and 90"));
    }
    let name = match body.name {
        None => "void cli".to_string(),
        Some(name) => {
            let name = name.trim().to_string();
            if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
                audit_token(
                    &state.pool,
                    access,
                    "void.token.create",
                    &app.id,
                    None,
                    "refused",
                )
                .await;
                return Err(ApiError::bad("name must be 1-128 characters"));
            }
            name
        }
    };
    let (meta, token) = super::super::void_platform::auth::mint_project_token_grant(
        state,
        access,
        &app.id,
        Some(name.clone()),
        Some(body.expires_in_days),
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "v1 project token mint failed");
        ApiError::internal_fixed("authority unavailable")
    })?;
    state.state_sync.mark_dirty();
    audit_token(
        &state.pool,
        access,
        "void.token.create",
        &app.id,
        Some(&meta.id),
        "ok",
    )
    .await;
    Ok(CreatedProjectTokenView {
        id: meta.id,
        name: meta.label,
        scopes: meta
            .scopes
            .iter()
            .map(|scope| scope.as_str().to_string())
            .collect(),
        created_at: meta.created_at,
        expires_at: meta.expires_at.unwrap_or_default(),
        last_used_at: None,
        token,
    })
}

pub async fn revoke_project_token(
    state: &AppState,
    access: &Access,
    project: &str,
    token_id: &str,
) -> Result<(), ApiError> {
    let app = resolve_token_project(state, access, project, "void.token.revoke", |access, id| {
        access.allows(Scope::ProjectDeploy, Some(id), None)
    })
    .await?;
    let token_id = token_id.trim();
    let marked = authority::is_project_token(&state.pool, token_id)
        .await
        .map_err(internal)?;
    let target = authority::get_grant(&state.pool, token_id)
        .await
        .map_err(internal)?;
    let owned = marked
        && target.as_ref().is_some_and(|target| {
            target.kind == authority::grants::GrantKind::Bearer
                && target.resource
                    == (Resource::Project {
                        project_id: app.id.clone(),
                    })
                && target.revoked_at.is_none()
                && super::super::void_platform::auth::may_administer(access, target)
        });
    if !owned {
        audit_token(
            &state.pool,
            access,
            "void.token.revoke",
            &app.id,
            None,
            "refused",
        )
        .await;
        return Err(ApiError::not_found("credential not found"));
    }
    let _guard = authority::ADMIN_MUTATE.lock().await;
    let mut tx = authority::begin_immediate(&state.pool)
        .await
        .map_err(internal)?;
    let revoked = authority::revoke_grant(&mut *tx, token_id)
        .await
        .unwrap_or(false);
    if !revoked {
        let _ = tx.rollback().await;
        audit_token(
            &state.pool,
            access,
            "void.token.revoke",
            &app.id,
            None,
            "refused",
        )
        .await;
        return Err(ApiError::not_found("credential not found"));
    }
    authority::write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "void.token.revoke".to_string(),
            project_id: Some(app.id.clone()),
            target_id: Some(token_id.to_string()),
            sha: None,
            scopes: access.scopes.clone(),
            outcome: "ok".to_string(),
        },
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "v1 project token revoke audit failed");
        ApiError::internal_fixed("authority unavailable")
    })?;
    tx.commit().await.map_err(internal)?;
    state.state_sync.mark_dirty();
    Ok(())
}

// ---------------------------------------------------------------------------
// Routes
// ---------------------------------------------------------------------------

pub fn router() -> Router<AppState> {
    use crate::api::v1::V1RouteExt;
    Router::new()
        .v1_route("/instance", get(instance_handler))
        .v1_route("/members", get(members_handler))
        .v1_route("/members/{principal_id}", delete(delete_member_handler))
        .v1_route(
            "/projects/{project_id}/tokens",
            get(list_tokens_handler).post(create_token_handler),
        )
        .v1_route(
            "/projects/{project_id}/tokens/{token_id}",
            delete(delete_token_handler),
        )
}

#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        instance_handler,
        me_handler,
        members_handler,
        delete_member_handler,
        list_tokens_handler,
        create_token_handler,
        delete_token_handler
    ),
    components(schemas(
        InstanceView,
        InstanceAiView,
        InstanceEmailView,
        InstanceIdentityView,
        MeView,
        MePrincipalView,
        MeIdentityView,
        MemberView,
        ProjectTokenView,
        CreatedProjectTokenView,
        CreateProjectTokenBody
    ))
)]
pub(super) struct ConsoleApi;

#[utoipa::path(
    get,
    path = "/api/v1/instance",
    responses((status = 200, description = "Instance facts", body = InstanceView)),
    security(("grant" = []))
)]
async fn instance_handler(
    State(state): State<AppState>,
    Extension(_access): Extension<Access>,
) -> Result<Json<InstanceView>, ApiError> {
    get_instance(&state).await.map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/members",
    responses((status = 200, description = "Instance principals", body = Vec<MemberView>)),
    security(("grant" = []))
)]
async fn members_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
) -> Result<Json<Vec<MemberView>>, ApiError> {
    list_members(&state, &access).await.map(Json)
}

#[utoipa::path(
    delete,
    path = "/api/v1/members/{principal_id}",
    params(("principal_id" = String, Path, description = "Principal id")),
    responses(
        (status = 200, description = "Member disabled"),
        (status = 404, description = "Member not found"),
        (status = 409, description = "Self or last admin refusal")
    ),
    security(("grant" = []))
)]
async fn delete_member_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(principal_id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    disable_member(&state, &access, &principal_id).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/tokens",
    params(("project_id" = String, Path, description = "Project id or slug")),
    responses((status = 200, description = "Live project tokens", body = Vec<ProjectTokenView>)),
    security(("grant" = []))
)]
async fn list_tokens_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Result<Json<Vec<ProjectTokenView>>, ApiError> {
    list_project_tokens(&state, &access, &project_id)
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/tokens",
    params(("project_id" = String, Path, description = "Project id or slug")),
    request_body = CreateProjectTokenBody,
    responses((status = 200, description = "Token minted; token shown once", body = CreatedProjectTokenView)),
    security(("grant" = []))
)]
async fn create_token_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<CreateProjectTokenBody>,
) -> Result<Json<CreatedProjectTokenView>, ApiError> {
    create_project_token(&state, &access, &project_id, body)
        .await
        .map(Json)
}

#[utoipa::path(
    delete,
    path = "/api/v1/projects/{project_id}/tokens/{token_id}",
    params(
        ("project_id" = String, Path, description = "Project id or slug"),
        ("token_id" = String, Path, description = "Token grant id")
    ),
    responses(
        (status = 200, description = "Token revoked"),
        (status = 404, description = "Token not found")
    ),
    security(("grant" = []))
)]
async fn delete_token_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, token_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    revoke_project_token(&state, &access, &project_id, &token_id).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::grants::{self, GrantKind, NewEntitlement, NewGrant};
    use crate::authority::Resource;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::{json, Value};
    use std::time::Duration;
    use tower::ServiceExt;

    async fn grant(
        h: &Harness,
        scopes: &[Scope],
        resource: Resource,
        label: &str,
        display: &str,
    ) -> (String, String) {
        let principal = crate::models::new_id();
        authority::create_principal(&h.state.pool, &principal, "operator", display)
            .await
            .expect("seed principal");
        let (_, bearer) = grants::create_grant_with_origin(
            &h.state.pool,
            &NewGrant {
                principal_id: principal.clone(),
                label: label.to_string(),
                scopes: scopes.to_vec(),
                resource,
                expires_at: None,
            },
            "oauth",
        )
        .await
        .expect("mint grant");
        (principal, bearer)
    }

    async fn http(
        h: &Harness,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let body = match body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let response = h
            .router
            .clone()
            .oneshot(builder.body(body).expect("request"))
            .await
            .expect("router call");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };
        (status, value)
    }

    async fn git(dir: &std::path::Path, args: &[&str]) -> String {
        crate::host::exec::run_cmd(
            "git",
            args,
            Some(dir),
            &[
                ("GIT_AUTHOR_NAME", "Ada Author"),
                ("GIT_AUTHOR_EMAIL", "ada@example.com"),
                ("GIT_COMMITTER_NAME", "Ada Author"),
                ("GIT_COMMITTER_EMAIL", "ada@example.com"),
            ],
            Duration::from_secs(30),
        )
        .await
        .unwrap_or_else(|e| panic!("git {args:?}: {e:#}"))
    }

    async fn seed_main(
        h: &Harness,
        slug: &str,
        message: &str,
    ) -> (String, crate::source::mirror::FakeNode) {
        let app = crate::db::get_app_by_slug(&h.state.pool, slug)
            .await
            .expect("app row")
            .expect("app seeded");
        // The test's platform node: outlives the publish below and every
        // mirror read the deployment/tree paths do after.
        let fake = crate::source::mirror::FakeNode::seed(&h.dir, &app.id)
            .await
            .expect("fake node");
        let work = h.dir.join(format!("work-{slug}"));
        std::fs::create_dir_all(work.join("src")).expect("worktree");
        std::fs::write(work.join("src/index.ts"), "export const a = 1;\n").expect("source");
        git(&work, &["init", "-q", "--initial-branch=main", "."]).await;
        git(&work, &["add", "-A"]).await;
        git(&work, &["commit", "-qm", message]).await;
        let sha = git(&work, &["rev-parse", "HEAD"]).await.trim().to_string();
        let bare = crate::git::forge::read_mirror(&h.state, &app.slug)
            .await
            .expect("mirror");
        git(
            &bare,
            &[
                "fetch",
                "-q",
                work.to_str().expect("work path"),
                "+refs/heads/*:refs/heads/*",
            ],
        )
        .await;
        crate::git::forge::publish_ref(&h.state, &app, "main", None, Some(&sha))
            .await
            .expect("publish main");
        (sha, fake)
    }

    #[tokio::test]
    async fn instance_endpoint_answers_any_grant_and_refuses_missing_bearer() {
        let h = Harness::new().await;
        let app = h.seed_app("instapp").await;
        let (_p, bearer) = grant(
            &h,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
            "reader",
            "Reader",
        )
        .await;
        let (status, body) = http(&h, "GET", "/api/v1/instance", Some(&bearer), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["baseDomain"], "localhost");
        assert_eq!(body["tenancy"], "single");
        assert_eq!(body["projects"], 1);
        assert_eq!(body["schemaVersion"], crate::schema_version::SCHEMA_VERSION);
        assert_eq!(
            body["platformVersion"],
            crate::api::void_platform::discovery::PLATFORM_VERSION
        );
        assert!(body["version"].is_string());
        assert!(body["celloVersion"].is_string());
        assert!(body["startedAt"].is_string());
        assert_eq!(
            body["ai"],
            json!({ "enabled": false, "upstreamHost": "", "aliases": 0 })
        );
        assert_eq!(
            body["email"],
            json!({
                "enabled": false,
                "domain": "",
                "recipients": "verified",
                "monthlyLimit": 200,
                "minuteLimit": 10
            })
        );
        assert_eq!(
            body["identity"]["issuer"],
            json!(h.state.config.public_identity_origin())
        );
        let (status, _) = http(&h, "GET", "/api/v1/instance", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        h.finish().await;
    }

    #[tokio::test]
    async fn instance_endpoint_reports_configured_ai_email_and_identity() {
        let h = Harness::with_config(|config| {
            config.void_proxy.ai_base_url = "https://api.openai.com/v1".into();
            config.void_proxy.ai_models =
                r#"{"@cf/meta/llama-3.3-70b": "gpt-4o-mini", "fast": "gpt-4o-mini"}"#.into();
            config.void_proxy.email_domain = "mail.example.com".into();
            config.void_proxy.smtp_host = "smtp.example.com".into();
            config.void_proxy.email_recipients = crate::config::EmailRecipientsPolicy::Any;
            config.void_proxy.email_monthly_limit = 50;
            config.void_proxy.email_minute_limit = 5;
        })
        .await;
        let (_p, bearer) = grant(
            &h,
            &[Scope::InstanceAdmin],
            Resource::Instance,
            "console",
            "Admin",
        )
        .await;
        let (status, body) = http(&h, "GET", "/api/v1/instance", Some(&bearer), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["ai"],
            json!({ "enabled": true, "upstreamHost": "api.openai.com", "aliases": 2 })
        );
        assert_eq!(
            body["email"],
            json!({
                "enabled": true,
                "domain": "mail.example.com",
                "recipients": "any",
                "monthlyLimit": 50,
                "minuteLimit": 5
            })
        );
        assert_eq!(
            body["identity"]["issuer"],
            json!(h.state.config.public_identity_origin())
        );
        h.finish().await;
    }

    #[tokio::test]
    async fn members_list_disable_self_last_admin_and_scope() {
        let h = Harness::new().await;
        let app = h.seed_app("membersapp").await;
        let (admin_id, admin_bearer) = grant(
            &h,
            &[Scope::InstanceAdmin],
            Resource::Instance,
            "console",
            "Admin",
        )
        .await;
        // Bob is the only standing administrator (entitlement, not a bearer).
        let bob = crate::models::new_id();
        authority::create_principal(&h.state.pool, &bob, "operator", "Bob")
            .await
            .expect("seed bob");
        authority::create_entitlement(
            &h.state.pool,
            &NewEntitlement {
                principal_id: bob.clone(),
                label: "operator".into(),
                scopes: vec![Scope::InstanceAdmin],
                resource: Resource::Instance,
            },
        )
        .await
        .expect("bob admin");
        // Cara is a plain member with a project-scoped token.
        let (cara, _cara_bearer) = grant(
            &h,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
            "plain",
            "cara@example.com",
        )
        .await;
        let (status, list) = http(&h, "GET", "/api/v1/members", Some(&admin_bearer), None).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let members = list.as_array().expect("array");
        let me = members
            .iter()
            .find(|m| m["principalId"] == json!(admin_id))
            .expect("self listed");
        assert_eq!(me["self"], true);
        let carol = members
            .iter()
            .find(|m| m["principalId"] == json!(cara))
            .expect("member listed");
        assert_eq!(carol["displayName"], "cara@example.com");
        assert_eq!(carol["email"], "cara@example.com");
        assert_eq!(carol["resource"], format!("project:{}", app.id));
        assert_eq!(carol["scopes"], json!(["project:read"]));
        assert_eq!(carol["disabled"], false);

        // Scope refusals: project grant and non-admin instance grant.
        let (_rp, project_bearer) = grant(
            &h,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
            "project",
            "Project",
        )
        .await;
        let (_np, narrow_bearer) = grant(
            &h,
            &[Scope::ProjectRead],
            Resource::Instance,
            "narrow",
            "Narrow",
        )
        .await;
        for bearer in [&project_bearer, &narrow_bearer] {
            let (status, _) = http(&h, "GET", "/api/v1/members", Some(bearer), None).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            let (status, _) = http(
                &h,
                "DELETE",
                &format!("/api/v1/members/{cara}"),
                Some(bearer),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }

        // Self refusal.
        let (status, body) = http(
            &h,
            "DELETE",
            &format!("/api/v1/members/{admin_id}"),
            Some(&admin_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "self");

        // Last-admin refusal: retire the first admin's grant so Bob is the
        // sole standing admin; the caller holds an operator-session grant,
        // which is not standing.
        let first_admin = authority::authenticate(&h.state.pool, &admin_bearer)
            .await
            .expect("auth query")
            .expect("admin authenticates");
        authority::revoke_grant(&h.state.pool, &first_admin.grant_id)
            .await
            .expect("revoke first admin");
        let (session_principal, session_bearer) = grant(
            &h,
            &[Scope::InstanceAdmin],
            Resource::Instance,
            crate::api::void_platform::operator_core::OPERATOR_SESSION_LABEL,
            "Session",
        )
        .await;
        let _ = session_principal;
        let (status, body) = http(
            &h,
            "DELETE",
            &format!("/api/v1/members/{bob}"),
            Some(&session_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "last_admin");

        // Happy disable of a plain member revokes its bearer grants and
        // refresh families.
        sqlx::query(
            "INSERT INTO oauth_refresh_family (family_id, client_id, principal_id, created_at) \
             VALUES ('fam-cara', 'client', ?, ?)",
        )
        .bind(&cara)
        .bind(crate::models::now_iso())
        .execute(&h.state.pool)
        .await
        .expect("seed refresh family");
        let (status, body) = http(
            &h,
            "DELETE",
            &format!("/api/v1/members/{cara}"),
            Some(&session_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], true);
        let disabled_at: Option<String> =
            sqlx::query_scalar("SELECT disabled_at FROM principal WHERE id = ?")
                .bind(&cara)
                .fetch_one(&h.state.pool)
                .await
                .expect("principal row");
        assert!(disabled_at.is_some());
        let live_grants: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM grant WHERE principal_id = ? AND revoked_at IS NULL",
        )
        .bind(&cara)
        .fetch_one(&h.state.pool)
        .await
        .expect("grant count");
        assert_eq!(live_grants, 0);
        let family_revoked: Option<String> = sqlx::query_scalar(
            "SELECT revoked_at FROM oauth_refresh_family WHERE family_id = 'fam-cara'",
        )
        .fetch_one(&h.state.pool)
        .await
        .expect("family");
        assert!(family_revoked.is_some());
        let (status, _) = http(
            &h,
            "DELETE",
            &format!("/api/v1/members/{cara}"),
            Some(&session_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "repeat disable is idempotent");
        let (status, _) = http(
            &h,
            "DELETE",
            "/api/v1/members/missing-member",
            Some(&session_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        h.finish().await;
    }

    #[tokio::test]
    async fn project_tokens_shown_once_scope_and_revoke() {
        let h = Harness::new().await;
        let app = h.seed_app("tokproj").await;
        let (owner, owner_bearer) = grant(
            &h,
            &[
                Scope::ProjectRead,
                Scope::ProjectDeploy,
                Scope::ProjectDataRead,
            ],
            Resource::Instance,
            "console",
            "Owner",
        )
        .await;
        // A plain project-scoped OAuth/access bearer the same principal holds
        // is not a minted token and must not appear in the token list.
        let _ = grants::create_grant(
            &h.state.pool,
            &NewGrant {
                principal_id: owner.clone(),
                label: "oauth access".into(),
                scopes: vec![Scope::ProjectRead, Scope::ProjectDeploy],
                resource: Resource::Project {
                    project_id: app.id.clone(),
                },
                expires_at: None,
            },
        )
        .await
        .expect("plain bearer");
        let (status, created) = http(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/tokens", app.slug),
            Some(&owner_bearer),
            Some(json!({ "name": "ci deploy", "expiresInDays": 30 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let token = created["token"].as_str().expect("token shown").to_string();
        let id = created["id"].as_str().expect("id").to_string();
        assert!(token.starts_with("nt_"), "{token}");
        assert_eq!(created["name"], "ci deploy");
        assert!(created["createdAt"].is_string());
        assert!(created["expiresAt"].is_string());
        let expiry =
            chrono::DateTime::parse_from_rfc3339(created["expiresAt"].as_str().expect("expiresAt"))
                .expect("rfc3339 expiry")
                .with_timezone(&chrono::Utc);
        assert!(
            expiry > chrono::Utc::now() + chrono::Duration::days(29),
            "{expiry}"
        );
        let scopes = created["scopes"].as_array().expect("scopes");
        assert!(scopes.iter().any(|s| s == "project:deploy"));
        assert!(scopes.iter().any(|s| s == "project:read"));

        let (status, listed) = http(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/tokens", app.slug),
            Some(&owner_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        let rows = listed.as_array().expect("array");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], id.as_str());
        assert_eq!(rows[0]["name"], "ci deploy");
        assert!(rows[0].get("token").is_none(), "token is never listed");
        assert!(!listed.to_string().contains(&token));

        // The minted bearer authenticates with its delegated scopes and
        // resolves the project by slug.
        let access = authority::authenticate(&h.state.pool, &token)
            .await
            .expect("auth query")
            .expect("token authenticates");
        assert_eq!(
            access.resource,
            Resource::Project {
                project_id: app.id.clone()
            }
        );
        let (status, project) = http(
            &h,
            "GET",
            &format!("/api/v1/projects/{}", app.slug),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{project}");
        assert_eq!(project["id"], app.id.as_str());

        // Scope/validation refusals.
        let (_pp, project_bearer) = grant(
            &h,
            &[Scope::ProjectDeploy, Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
            "project",
            "Project",
        )
        .await;
        let (status, _) = http(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/tokens", app.id),
            Some(&project_bearer),
            Some(json!({ "name": "nope", "expiresInDays": 10 })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (_ro, read_only_bearer) = grant(
            &h,
            &[Scope::ProjectRead],
            Resource::Instance,
            "readonly",
            "Read Only",
        )
        .await;
        let (status, _) = http(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/tokens", app.id),
            Some(&read_only_bearer),
            Some(json!({ "name": "nope", "expiresInDays": 10 })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let create_refusals: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE action = 'void.token.create' \
             AND outcome = 'refused' AND project_id = ?",
        )
        .bind(&app.id)
        .fetch_one(&h.state.pool)
        .await
        .expect("audit count");
        assert_eq!(create_refusals, 1);
        let wrong_refusals: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE action = 'void.token.list' \
             AND outcome = 'refused' AND project_id = ?",
        )
        .bind(&app.id)
        .fetch_one(&h.state.pool)
        .await
        .expect("audit count");
        assert_eq!(wrong_refusals, 0);
        let (status, _) = http(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/tokens", app.id),
            Some(&owner_bearer),
            Some(json!({ "name": "bad\u{0007}name", "expiresInDays": 10 })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        for days in [0, 91] {
            let (status, _) = http(
                &h,
                "POST",
                &format!("/api/v1/projects/{}/tokens", app.id),
                Some(&owner_bearer),
                Some(json!({ "name": "bad", "expiresInDays": days })),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "days={days}");
        }

        // Revoke: it is gone from the list and no longer authenticates.
        let (status, body) = http(
            &h,
            "DELETE",
            &format!("/api/v1/projects/{}/tokens/{id}", app.id),
            Some(&owner_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], true);
        let (_, listed) = http(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/tokens", app.id),
            Some(&owner_bearer),
            None,
        )
        .await;
        assert_eq!(listed.as_array().map(Vec::len), Some(0));
        assert!(authority::authenticate(&h.state.pool, &token)
            .await
            .expect("auth query")
            .is_none());
        let (status, _) = http(
            &h,
            "DELETE",
            &format!("/api/v1/projects/{}/tokens/{id}", app.id),
            Some(&owner_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let _ = GrantKind::Bearer;
        h.finish().await;
    }

    #[tokio::test]
    async fn project_fields_and_slug_resolution_with_id_precedence() {
        let h = Harness::new().await;
        let app = h.seed_app("slugapp").await;
        let other = h.seed_app("otherslug").await;
        // Verified custom domains win over the platform URL; pending ones
        // stay out of `domains`.
        crate::db::add_domain(
            &h.state.pool,
            &app.id,
            "www.example.com",
            crate::models::DomainStatus::Verified,
            "tok",
            Some("2026-01-01T00:00:00.000Z"),
        )
        .await
        .expect("verified domain");
        crate::db::add_domain(
            &h.state.pool,
            &app.id,
            "pending.example.com",
            crate::models::DomainStatus::Pending,
            "tok2",
            None,
        )
        .await
        .expect("pending domain");
        let (_d, deploy_bearer) = grant(
            &h,
            &[
                Scope::ProjectRead,
                Scope::ProjectDeploy,
                Scope::InstanceProjects,
            ],
            Resource::Instance,
            "deployer",
            "Deployer",
        )
        .await;
        let sha = "a".repeat(40);
        let (status, attempt) = http(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/deployments", app.slug),
            Some(&deploy_bearer),
            Some(json!({ "sha": sha })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{attempt}");
        let (status, project) = http(
            &h,
            "GET",
            &format!("/api/v1/projects/{}", app.slug),
            Some(&deploy_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{project}");
        assert_eq!(project["url"], "https://www.example.com");
        assert_eq!(project["domains"], json!(["www.example.com"]));
        let last = &project["lastDeployment"];
        assert_eq!(last["id"], attempt["id"]);
        assert_eq!(last["status"], "queued");
        assert_eq!(last["sha"], sha);
        assert!(last["createdAt"].is_string());
        assert!(last["updatedAt"].is_string());
        // A newer preview attempt must not displace the production
        // lastDeployment on the project read.
        sqlx::query(
            "INSERT INTO deployment_target (id, app_id, kind, source_ref, created_at, updated_at) \
             VALUES ('preview-target-last', ?, 'preview', 'refs/heads/feat', ?, ?)",
        )
        .bind(&app.id)
        .bind(crate::models::now_iso())
        .bind(crate::models::now_iso())
        .execute(&h.state.pool)
        .await
        .expect("preview target");
        sqlx::query(
            "INSERT INTO target_deployment (id, target_id, generation, sha, intent, status, created_at, updated_at) \
             VALUES ('preview-attempt-last', 'preview-target-last', 0, ?, 'deploy', 'queued', \
                     '2999-01-01T00:00:00.000Z', '2999-01-01T00:00:00.000Z')",
        )
        .bind("b".repeat(40))
        .execute(&h.state.pool)
        .await
        .expect("preview attempt");
        let (status, project_again) = http(
            &h,
            "GET",
            &format!("/api/v1/projects/{}", app.slug),
            Some(&deploy_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{project_again}");
        assert_eq!(project_again["lastDeployment"]["id"], attempt["id"]);

        // Fallback URL for a project with no verified custom domain.
        let (status, other_project) = http(
            &h,
            "GET",
            &format!("/api/v1/projects/{}", other.slug),
            Some(&deploy_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{other_project}");
        assert_eq!(
            other_project["url"],
            format!("https://{}.localhost", other.slug)
        );
        assert_eq!(other_project["domains"], json!([]));

        // Ids win on collision: make one fresh app's id equal another
        // fresh app's slug.
        let (_, instance_read) = grant(
            &h,
            &[Scope::ProjectRead],
            Resource::Instance,
            "reader",
            "Reader",
        )
        .await;
        let id_app = h.seed_app("idapp").await;
        let collision_slug_app = h.seed_app("collision").await;
        sqlx::query("UPDATE app SET id = 'collision' WHERE id = ?")
            .bind(&id_app.id)
            .execute(&h.state.pool)
            .await
            .expect("force id collision");
        let resolved = crate::service::projects::resolve_project(&h.state.pool, "collision")
            .await
            .expect("resolves");
        assert_eq!(resolved.id, "collision", "id beats slug on collision");
        assert_eq!(resolved.slug, "idapp");
        assert_ne!(resolved.id, collision_slug_app.id);
        // The id-winner is what the route resolves to.
        let (status, by_key) = http(
            &h,
            "GET",
            "/api/v1/projects/collision",
            Some(&instance_read),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{by_key}");
        assert_eq!(by_key["id"], "collision");
        assert_eq!(by_key["slug"], "idapp");
        // A project-scoped grant for the slug-shadowed row cannot reach it
        // through the colliding key (403) but can by its own id.
        let (_, scoped) = grant(
            &h,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: collision_slug_app.id.clone(),
            },
            "scoped",
            "Scoped",
        )
        .await;
        let (status, _) = http(
            &h,
            "GET",
            &format!("/api/v1/projects/{}", collision_slug_app.slug),
            Some(&scoped),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, own) = http(
            &h,
            "GET",
            &format!("/api/v1/projects/{}", collision_slug_app.id),
            Some(&scoped),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{own}");
        assert_eq!(own["id"], collision_slug_app.id.as_str());
        // A foreign slug is 403 for a project-scoped grant too.
        let (status, _) = http(
            &h,
            "GET",
            &format!("/api/v1/projects/{}", other.slug),
            Some(&scoped),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        h.finish().await;
    }

    #[tokio::test]
    async fn deployment_metadata_and_cancel_over_v1() {
        let h = Harness::new().await;
        let app = h.seed_app("deploymeta").await;
        let (sha, _fake) = seed_main(&h, "deploymeta", "feat: first line\n\nbody text").await;
        let (_deployer, deployer_bearer) = grant(
            &h,
            &[Scope::ProjectRead, Scope::ProjectDeploy],
            Resource::Instance,
            "console",
            "Ada",
        )
        .await;
        let (status, attempt) = http(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/deployments", app.slug),
            Some(&deployer_bearer),
            Some(json!({ "sha": sha })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{attempt}");
        let attempt_id = attempt["id"].as_str().expect("attempt id").to_string();
        assert_eq!(attempt["commitMessage"], "feat: first line");
        assert_eq!(attempt["commitAuthor"], "Ada Author");
        assert_eq!(attempt["actor"], "Ada");
        assert!(attempt.get("finishedAt").is_none());

        // A coalesced retry by a different actor must keep the original
        // attempt's actor, not the newest audit row for the SHA.
        let (_second, second_bearer) = grant(
            &h,
            &[Scope::ProjectRead, Scope::ProjectDeploy],
            Resource::Instance,
            "console-2",
            "Grace",
        )
        .await;
        let (status, coalesced) = http(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/deployments", app.slug),
            Some(&second_bearer),
            Some(json!({ "sha": sha })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{coalesced}");
        assert_eq!(coalesced["id"], attempt_id.as_str());
        assert_eq!(coalesced["actor"], "Ada");

        // A project-scoped reader gets commit metadata but no actor name.
        let (_project_reader, project_bearer) = grant(
            &h,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
            "project-reader",
            "Reader",
        )
        .await;
        let (status, scoped_attempt) = http(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/deployments/{}", app.slug, attempt_id),
            Some(&project_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{scoped_attempt}");
        assert_eq!(scoped_attempt["commitMessage"], "feat: first line");
        assert!(scoped_attempt.get("actor").is_none());

        // GET by slug returns the same enriched attempt.
        let (status, fetched) = http(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/deployments/{}", app.slug, attempt_id),
            Some(&deployer_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{fetched}");
        assert_eq!(fetched["commitMessage"], "feat: first line");
        assert_eq!(fetched["commitAuthor"], "Ada Author");
        assert_eq!(fetched["actor"], "Ada");

        // List also carries the enrichment.
        let (status, page) = http(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/deployments", app.slug),
            Some(&deployer_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let row = &page["deployments"][0];
        assert_eq!(row["id"], attempt_id.as_str());
        assert_eq!(row["commitMessage"], "feat: first line");

        // Cancel: scope refusal first.
        let (_reader, reader_bearer) = grant(
            &h,
            &[Scope::ProjectRead],
            Resource::Instance,
            "reader",
            "Reader",
        )
        .await;
        let (status, _) = http(
            &h,
            "POST",
            &format!(
                "/api/v1/projects/{}/deployments/{}/cancel",
                app.slug, attempt_id
            ),
            Some(&reader_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Cancelling the queued attempt closes it and returns the updated
        // attempt with a terminal finishedAt.
        let (status, cancelled) = http(
            &h,
            "POST",
            &format!(
                "/api/v1/projects/{}/deployments/{}/cancel",
                app.slug, attempt_id
            ),
            Some(&deployer_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        assert_eq!(cancelled["id"], attempt_id.as_str());
        assert_eq!(cancelled["status"], "cancelled");
        assert!(cancelled["finishedAt"].is_string(), "{cancelled}");

        // A terminal attempt is not cancellable.
        let (status, body) = http(
            &h,
            "POST",
            &format!(
                "/api/v1/projects/{}/deployments/{}/cancel",
                app.id, attempt_id
            ),
            Some(&deployer_bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "not_cancellable");
        h.finish().await;
    }

    #[tokio::test]
    async fn project_token_outlives_short_bearer_and_dies_with_principal() {
        let h = Harness::new().await;
        let app = h.seed_app("tokexpiry").await;
        let principal = crate::models::new_id();
        authority::create_principal(&h.state.pool, &principal, "operator", "Owner")
            .await
            .expect("principal");
        authority::create_entitlement(
            &h.state.pool,
            &NewEntitlement {
                principal_id: principal.clone(),
                label: "console".into(),
                scopes: vec![Scope::InstanceAdmin],
                resource: Resource::Instance,
            },
        )
        .await
        .expect("standing entitlement");
        let bearer_expiry = (chrono::Utc::now() + chrono::Duration::minutes(15))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let (_meta, short_bearer) = grants::create_grant(
            &h.state.pool,
            &NewGrant {
                principal_id: principal.clone(),
                label: "oauth access".into(),
                scopes: vec![
                    Scope::ProjectRead,
                    Scope::ProjectDeploy,
                    Scope::ProjectDataRead,
                ],
                resource: Resource::Instance,
                expires_at: Some(bearer_expiry.clone()),
            },
        )
        .await
        .expect("short bearer");
        let (status, created) = http(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/tokens", app.slug),
            Some(&short_bearer),
            Some(json!({ "name": "ci deploy", "expiresInDays": 30 })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let token = created["token"].as_str().expect("token").to_string();
        let minted_expiry =
            chrono::DateTime::parse_from_rfc3339(created["expiresAt"].as_str().expect("expiresAt"))
                .expect("rfc3339")
                .with_timezone(&chrono::Utc);
        let bearer_time =
            chrono::DateTime::parse_from_rfc3339(&bearer_expiry).expect("bearer expiry");
        assert!(
            minted_expiry > bearer_time.with_timezone(&chrono::Utc) + chrono::Duration::days(20),
            "minted token must outlive the 15-minute bearer: {minted_expiry}"
        );

        // Expire the bearer: the minted token still authenticates.
        let expired_access = authority::authenticate(&h.state.pool, &short_bearer)
            .await
            .expect("auth query")
            .expect("bearer authenticates before expiry");
        sqlx::query("UPDATE grant SET expires_at = '2000-01-01T00:00:00.000Z' WHERE id = ?")
            .bind(&expired_access.grant_id)
            .execute(&h.state.pool)
            .await
            .expect("expire bearer");
        assert!(authority::authenticate(&h.state.pool, &short_bearer)
            .await
            .expect("auth query")
            .is_none());
        let (status, project) = http(
            &h,
            "GET",
            &format!("/api/v1/projects/{}", app.slug),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{project}");
        assert_eq!(project["id"], app.id.as_str());

        // Disabling the principal still revokes the token.
        let mut conn = h.state.pool.acquire().await.expect("conn");
        authority::disable_principal(&mut conn, "admin", &principal)
            .await
            .expect("disable principal");
        drop(conn);
        assert!(authority::authenticate(&h.state.pool, &token)
            .await
            .expect("auth query")
            .is_none());
        h.finish().await;
    }

    #[tokio::test]
    async fn disable_member_rechecks_caller_admin_standing() {
        let h = Harness::new().await;
        let app = h.seed_app("staleadmin").await;
        let (_admin, admin_bearer) = grant(
            &h,
            &[Scope::InstanceAdmin],
            Resource::Instance,
            "console",
            "Admin",
        )
        .await;
        let (target, _target_bearer) = grant(
            &h,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
            "plain",
            "Plain",
        )
        .await;
        let stale = authority::authenticate(&h.state.pool, &admin_bearer)
            .await
            .expect("auth query")
            .expect("admin authenticates");
        authority::revoke_grant(&h.state.pool, &stale.grant_id)
            .await
            .expect("revoke caller grant");
        let result = disable_member(&h.state, &stale, &target).await;
        assert!(matches!(result, Err(ApiError::Forbidden(_))));
        let disabled: Option<String> =
            sqlx::query_scalar("SELECT disabled_at FROM principal WHERE id = ?")
                .bind(&target)
                .fetch_one(&h.state.pool)
                .await
                .expect("principal row");
        assert!(disabled.is_none());

        let (disabled_admin, disabled_bearer) = grant(
            &h,
            &[Scope::InstanceAdmin],
            Resource::Instance,
            "console-2",
            "Admin2",
        )
        .await;
        let stale_disabled = authority::authenticate(&h.state.pool, &disabled_bearer)
            .await
            .expect("auth query")
            .expect("admin authenticates");
        sqlx::query("UPDATE principal SET disabled_at = ? WHERE id = ?")
            .bind(crate::models::now_iso())
            .bind(&disabled_admin)
            .execute(&h.state.pool)
            .await
            .expect("disable caller");
        let result = disable_member(&h.state, &stale_disabled, &target).await;
        assert!(matches!(result, Err(ApiError::Forbidden(_))));
        h.finish().await;
    }

    #[tokio::test]
    async fn slug_works_on_non_self_resolving_routes() {
        let h = Harness::new().await;
        let app = h.seed_app("slugroutes").await;
        let (_sha, _fake) = seed_main(&h, "slugroutes", "feat: slug routes").await;
        let (_p, bearer) = grant(
            &h,
            &[Scope::ProjectRead, Scope::ProjectDeploy],
            Resource::Project {
                project_id: app.id.clone(),
            },
            "scoped",
            "Scoped",
        )
        .await;
        for suffix in [
            "settings",
            "domains",
            "targets",
            "deployments",
            "env",
            "tree",
            "ci/required-checks",
        ] {
            let path = format!("/api/v1/projects/{}/{suffix}", app.slug);
            let (status, body) = http(&h, "GET", &path, Some(&bearer), None).await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
        }
        let (status, body) = http(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/builds/does-not-exist", app.slug),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        h.finish().await;
    }

    async fn link_test_user(h: &Harness, principal: &str, email: &str, name: &str) -> String {
        let user = crate::identity::store::create_user(&h.state.pool, email, true, "", name)
            .await
            .expect("identity user");
        let mut conn = h.state.pool.acquire().await.expect("conn");
        crate::authority::operator::link_identity(&mut conn, principal, &user.id)
            .await
            .expect("link identity");
        user.id
    }

    async fn me_get(
        h: &Harness,
        bearer: Option<&str>,
        cookie: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        let mut builder = Request::builder().method("GET").uri("/api/v1/me");
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        if let Some(cookie) = cookie {
            builder = builder.header("cookie", cookie);
        }
        let res = h
            .router
            .clone()
            .oneshot(builder.body(Body::empty()).expect("request"))
            .await
            .expect("router call");
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, headers, value)
    }

    #[tokio::test]
    async fn me_reports_principal_identity_and_scopes() {
        let h = Harness::new().await;
        let app = h.seed_app("meproj").await;

        // Instance-scoped admin grant, linked Noite ID user.
        let (admin, admin_bearer) = grant(
            &h,
            &[Scope::InstanceAdmin],
            Resource::Instance,
            "console",
            "Ada Admin",
        )
        .await;
        let admin_user = link_test_user(&h, &admin, "ada@example.com", "Ada").await;
        let (status, headers, body) = me_get(&h, Some(&admin_bearer), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            body,
            json!({
                "principal": { "id": admin, "name": "Ada Admin", "admin": true },
                "identity": {
                    "sub": admin_user,
                    "email": "ada@example.com",
                    "name": "Ada"
                },
                "scopes": ["instance:admin"]
            })
        );

        // Non-admin instance grant, unlinked principal: identity is null.
        let (_member, member_bearer) = grant(
            &h,
            &[Scope::ProjectRead],
            Resource::Instance,
            "reader",
            "Reader",
        )
        .await;
        let (status, _, body) = me_get(&h, Some(&member_bearer), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["principal"]["admin"], false);
        assert_eq!(body["principal"]["name"], "Reader");
        assert_eq!(body["identity"], Value::Null);
        assert_eq!(body["scopes"], json!(["project:read"]));

        // A disabled Noite ID user is no longer reported as the linked
        // identity even though the principal link row remains.
        sqlx::query("UPDATE identity_user SET disabled_at = ? WHERE id = ?")
            .bind(crate::models::now_iso())
            .bind(&admin_user)
            .execute(&h.state.pool)
            .await
            .expect("disable identity user");
        let (status, _, body) = me_get(&h, Some(&admin_bearer), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["identity"], Value::Null);

        // Project-scoped grant / project token is human-only refused.
        let (_project, project_bearer) = grant(
            &h,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
            "project token",
            "Project",
        )
        .await;
        let (status, _, body) = me_get(&h, Some(&project_bearer), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "forbidden");

        // No credential: 401.
        let (status, _, _) = me_get(&h, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        h.finish().await;
    }

    #[tokio::test]
    async fn me_accepts_runner_session_and_refuses_anonymous() {
        let h = Harness::new().await;
        let principal = crate::models::new_id();
        authority::create_principal(&h.state.pool, &principal, "operator", "Session Op")
            .await
            .expect("principal");
        let user_id = link_test_user(&h, &principal, "op@example.com", "Op Name").await;
        authority::create_entitlement(
            &h.state.pool,
            &crate::authority::NewEntitlement {
                principal_id: principal.clone(),
                label: "standing".to_string(),
                scopes: vec![Scope::InstanceAdmin],
                resource: Resource::Instance,
            },
        )
        .await
        .expect("entitlement");
        let project = h.seed_app("mesessionproj").await;
        authority::create_entitlement(
            &h.state.pool,
            &crate::authority::NewEntitlement {
                principal_id: principal.clone(),
                label: "project standing".to_string(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Project {
                    project_id: project.id.clone(),
                },
            },
        )
        .await
        .expect("project entitlement");
        let (_session_id, session_token) = crate::authority::create_session(
            &h.state.pool,
            &principal,
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        .expect("session");
        let cookie = format!("{}={session_token}", crate::authority::SESSION_COOKIE);
        let (status, headers, body) = me_get(&h, None, Some(&cookie)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            body,
            json!({
                "principal": { "id": principal, "name": "Session Op", "admin": true },
                "identity": { "sub": user_id, "email": "op@example.com", "name": "Op Name" },
                "scopes": ["instance:admin"]
            })
        );
        let (status, _, _) = me_get(&h, None, Some("__Host-noite_session=unknown")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _, _) = me_get(&h, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        h.finish().await;
    }
}
