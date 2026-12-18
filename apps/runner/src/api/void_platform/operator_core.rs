//! Void operator API core (`/operator/v1`, stack spec §13).
//!
//! The stock `void` CLI's `void platform ...` commands talk to
//! `/operator/v1/*` with an **operator session token** obtained from
//! `POST /operator/v1/session`. Noite has one identity store
//! ([`crate::authority`]): a platform administrator is a live operator
//! principal holding instance-scoped `instance:admin` standing (entitlement
//! or live instance grant). This module maps that model onto the operator
//! wire contract:
//!
//! - `POST /operator/v1/session` exchanges a full API session (a Noite
//!   grant bearer, or a passkey `ns_` session token) for a one-hour
//!   instance-admin grant tracked in `void_operator_session`. Non-admin
//!   principals get the CLI's 403 `An active administrator account is
//!   required.`; existing operator tokens cannot bootstrap a new session.
//! - Every other `/operator/v1/*` route runs the same middleware chain:
//!   a strict JSON object body parser (32 KiB, `Content-Type:
//!   application/json`, `dryRun` validated), the operator token check
//!   (`authority::authenticate` + live session row + operator principal +
//!   independent instance-admin standing excluding operator-session grants),
//!   and the intent/outcome audit middleware that writes
//!   `void_operator_event` rows for `/system/events` (skipped for
//!   `dryRun` previews and `/session/logout`). Mutation handlers also write
//!   [`crate::authority::write_audit`] rows like neighbouring Void handlers.
//! - Mutation POSTs implement the CLI's two-phase protocol: with
//!   `dryRun: true` they return `{dryRun: true, action, target, ...}` and
//!   touch nothing; without it they apply and return the action result.
//!   Responses carry `Cache-Control: no-store` and
//!   `X-Void-Operator-Api-Version: 1`; errors are always the CLI's
//!   `{error, message, details?}` JSON envelope (including a JSON 404 for
//!   unknown `/operator/v1` endpoints).
//!
//! ## Router extension point
//!
//! Follow-up operator families (config, plans, security, email, zero-trust,
//! workers, invitations, system maintenance) live in a separate
//! `operator_extras.rs`. They must NOT edit this file: create
//! `void_platform/operator_extras.rs` with
//!
//! ```ignore
//! pub(super) fn router() -> axum::Router<crate::AppState> {
//!     use axum::routing::{get, post};
//!     axum::Router::new()
//!         .route("/operator/v1/config/plans", get(my_list_handler))
//!         .route("/operator/v1/config/plans/add", post(my_add_handler))
//! }
//! ```
//!
//! and in `void_platform/mod.rs` mount
//! `operator_core::router_with_extras(state, operator_extras::router())`.
//! Extras handlers use paths rooted at `/operator/v1/...` and receive
//! `State<AppState>`, `Extension<operator_core::OperatorAuth>` and (on POST)
//! `Extension<operator_core::OperatorBody>`; the core middleware wraps the
//! extras routes with body parsing, operator auth, session/audit logging and
//! the `X-Void-Operator-Api-Version` / `Cache-Control` headers automatically.
//! Shared helpers (`err_json`, `pagination`, `preview`, `string_field`,
//! `dry_run`, `authority_audit`, `capabilities_json`) are re-exported at
//! `operator_core::*` for the same use.

use std::collections::HashMap;

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post},
    Json, Router,
};
use serde_json::{json, Map, Value};
use sqlx::SqlitePool;

use crate::authority::{self, Access, Resource, Scope};
use crate::models;
use crate::AppState;

#[path = "operator/builds.rs"]
mod builds;
#[path = "operator/deployments.rs"]
mod deployments;
#[path = "operator/projects.rs"]
mod projects;
#[path = "operator/session.rs"]
mod session;
#[path = "operator/shared.rs"]
mod shared;
#[path = "operator/system.rs"]
mod system;
#[cfg(test)]
#[path = "operator/tests.rs"]
mod tests;
#[path = "operator/users.rs"]
mod users;

#[allow(unused_imports)]
pub(super) use shared::capabilities_json;

/// Request body cap, identical to the upstream operator API's 32 KiB limit.
const MAX_OPERATOR_BODY_BYTES: usize = 32 * 1024;

/// Label of the short-lived elevation grants minted by `POST /session`.
pub(crate) const OPERATOR_SESSION_LABEL: &str = "void operator session";

/// What the authenticated operator middleware attaches to every request.
#[derive(Debug, Clone)]
pub(super) struct OperatorAuth {
    pub access: Access,
    pub session_id: String,
    pub login: String,
}

/// The parsed, validated JSON object body of an operator POST.
#[derive(Debug, Clone)]
pub(super) struct OperatorBody(pub Map<String, Value>);

/// Build `/operator/v1` with additional operator-family routes mounted
/// inside the same body/auth/audit middleware chain. See the module docs for
/// the exact contract of `extras`.
pub(super) fn router_with_extras(state: &AppState, extras: Router<AppState>) -> Router<AppState> {
    let bootstrap = Router::new()
        .route("/operator/v1/session", post(session::create_session))
        .route_layer(middleware::from_fn(body_middleware));

    let mut authed = Router::new()
        .route("/operator/v1/session", get(session::get_session))
        .route("/operator/v1/session/logout", post(session::logout))
        .route("/operator/v1/users", get(users::list_users))
        .route("/operator/v1/users/{id}", get(users::get_user))
        .route("/operator/v1/users/{id}/role", post(users::set_role))
        .route("/operator/v1/users/{id}/plan", post(users::set_plan))
        .route("/operator/v1/users/{id}/suspend", post(users::suspend_user))
        .route("/operator/v1/users/{id}/restore", post(users::restore_user))
        .route("/operator/v1/users/{id}/delete", post(users::delete_user))
        .route("/operator/v1/projects", get(projects::list_projects))
        .route("/operator/v1/projects/{id}", get(projects::get_project))
        .route(
            "/operator/v1/projects/{id}/delete",
            post(projects::delete_project),
        )
        .route(
            "/operator/v1/projects/{id}/owner",
            post(projects::transfer_owner),
        )
        .route(
            "/operator/v1/deployments",
            get(deployments::list_deployments),
        )
        .route(
            "/operator/v1/deployments/{id}",
            get(deployments::get_deployment),
        )
        .route(
            "/operator/v1/deployments/{id}/cancel",
            post(deployments::cancel_deployment),
        )
        .route(
            "/operator/v1/deployments/{id}/migrate-assets",
            post(deployments::migrate_assets),
        )
        .route(
            "/operator/v1/deployments/{id}/logs",
            get(deployments::deployment_logs),
        )
        .route("/operator/v1/builds/{id}", get(builds::get_build))
        .route("/operator/v1/builds/{id}/logs", get(builds::build_logs))
        .route("/operator/v1/system/overview", get(system::overview))
        .route("/operator/v1/system/health", get(system::health))
        .route("/operator/v1/system/events", get(system::events));
    if extras.has_routes() {
        authed = authed.merge(extras);
    }
    authed = authed.route("/operator/v1/{*rest}", any(operator_not_found));
    let authed = authed
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            audit_middleware,
        ))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .route_layer(middleware::from_fn(body_middleware));

    bootstrap
        .merge(authed)
        .layer(middleware::from_fn(headers_middleware))
}

async fn operator_not_found() -> Response {
    err_json(
        StatusCode::NOT_FOUND,
        "not_found",
        "Unknown operator API endpoint.",
    )
}

async fn headers_middleware(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
        .headers_mut()
        .insert("x-void-operator-api-version", HeaderValue::from_static("1"));
    response
}

/// The CLI's error envelope. Always includes `error` and `message`; `details`
/// only when the operation has machine-readable recovery data.
pub(super) fn err_json(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    err_json_details(status, code, message, None)
}

pub(super) fn err_json_details(
    status: StatusCode,
    code: &str,
    message: impl Into<String>,
    details: Option<Value>,
) -> Response {
    let mut body = json!({ "error": code, "message": message.into() });
    if let Some(details) = details {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("details".to_string(), details);
        }
    }
    (status, Json(body)).into_response()
}

pub(super) fn invalid_argument(message: impl Into<String>) -> Response {
    err_json(StatusCode::BAD_REQUEST, "invalid_argument", message)
}

pub(super) fn internal_error() -> Response {
    err_json(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        "The operator request failed. Inspect platform events before retrying a mutation.",
    )
}

/// Parse an operator POST body with the upstream content-type/object/size/
/// `dryRun` rules and expose it as [`OperatorBody`]. GETs pass through.
async fn body_middleware(req: Request, next: Next) -> Response {
    if req.method() != Method::POST {
        return next.run(req).await;
    }
    let (mut parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_OPERATOR_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return err_json(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "Operator request bodies must not exceed 32 KiB.",
            )
        }
    };
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if content_type != "application/json" {
        return err_json(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "invalid_content_type",
            "Send an application/json request body.",
        );
    }
    let parsed: Value = match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) => value,
        Err(_) => {
            return err_json(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "The request body must be valid JSON.",
            )
        }
    };
    let Some(map) = parsed.as_object().cloned() else {
        return err_json(
            StatusCode::BAD_REQUEST,
            "invalid_json",
            "The request body must be a JSON object.",
        );
    };
    if let Some(dry_run_value) = map.get("dryRun") {
        if !dry_run_value.is_boolean() {
            return invalid_argument("dryRun must be a boolean.");
        }
    }
    parts.extensions.insert(OperatorBody(map));
    let req = Request::from_parts(parts, Body::from(bytes));
    next.run(req).await
}

fn bearer_from_headers(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get_all(header::AUTHORIZATION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|value| value.strip_prefix("Bearer ").map(str::to_string))
}

async fn auth_middleware(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let Some(token) = bearer_from_headers(req.headers()) else {
        return err_json(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "An operator bearer token is required. Run `void platform auth login`.",
        );
    };
    let access = match authority::authenticate(&state.pool, &token).await {
        Ok(Some(access)) => access,
        Ok(None) => {
            return err_json(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "Invalid or expired operator token.",
            )
        }
        Err(error) => {
            tracing::error!(error = %error, "operator token lookup failed");
            return err_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable",
            );
        }
    };
    if !matches!(access.resource, Resource::Instance)
        || !access.allows(Scope::InstanceAdmin, None, None)
    {
        return err_json(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Invalid or expired operator token.",
        );
    }
    // Only the elevated session grant minted by POST /session is an operator
    // credential; a raw instance-admin bootstrap grant is an API bearer.
    let session: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, expires_at, revoked_at FROM void_operator_session WHERE grant_id = ?",
    )
    .bind(&access.grant_id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    let Some((session_id, expires_at, revoked_at)) = session else {
        return err_json(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Invalid or expired operator token.",
        );
    };
    if revoked_at.is_some() || expires_at <= models::now_iso() {
        return err_json(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "The operator session has expired or was revoked.",
        );
    }
    let principal: Option<(String, String, Option<String>)> =
        sqlx::query_as("SELECT kind, display, disabled_at FROM principal WHERE id = ?")
            .bind(&access.principal_id)
            .fetch_optional(&state.pool)
            .await
            .unwrap_or(None);
    let Some((kind, display, disabled_at)) = principal else {
        return err_json(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Invalid or expired operator token.",
        );
    };
    if kind != "operator" || disabled_at.is_some() {
        return err_json(
            StatusCode::FORBIDDEN,
            "forbidden",
            "An active administrator account is required.",
        );
    }
    // Standing must exist independently of the presenting operator-session
    // grant: an admin-socket entitlement revocation leaves that grant and
    // session row alive until expiry, so re-check the independent union per
    // request instead of trusting the elevated token itself.
    match shared::principal_admin_standing(&state.pool, &access.principal_id).await {
        Ok(true) => {}
        Ok(false) => {
            return err_json(
                StatusCode::FORBIDDEN,
                "forbidden",
                "An active administrator account is required.",
            )
        }
        Err(error) => {
            tracing::error!(error = %error, "operator standing lookup failed");
            return err_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable",
            );
        }
    }
    let login = shared::login_for(&display, &access.principal_id);
    req.extensions_mut().insert(OperatorAuth {
        access,
        session_id,
        login,
    });
    next.run(req).await
}

/// Durable operator audit: one `void_operator_event` row per applied
/// (non-`dryRun`, non-logout) mutation, with an allowlisted target string
/// shaped like upstream's `auditTarget`. Previews and reads write nothing.
async fn audit_middleware(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if req.method() != Method::POST || req.uri().path().ends_with("/session/logout") {
        return next.run(req).await;
    }
    let Some(auth) = req.extensions().get::<OperatorAuth>().cloned() else {
        return next.run(req).await;
    };
    let Some(body) = req.extensions().get::<OperatorBody>().cloned() else {
        return next.run(req).await;
    };
    if dry_run(&body.0) {
        return next.run(req).await;
    }
    let path = req.uri().path();
    let relative = path
        .strip_prefix("/operator/v1/")
        .unwrap_or(path)
        .to_string();
    let target = audit_target(&relative, &body.0);
    let event_id = models::new_id();
    if let Err(error) = sqlx::query(
        "INSERT INTO void_operator_event \
         (id, actor_id, login, action, target, status, http_status, created_at) \
         VALUES (?, ?, ?, ?, ?, 'pending', NULL, ?)",
    )
    .bind(&event_id)
    .bind(&auth.access.principal_id)
    .bind(&auth.login)
    .bind(&relative)
    .bind(&target)
    .bind(models::now_iso())
    .execute(&state.pool)
    .await
    {
        tracing::error!(error = %error, "operator audit intent insert failed");
        return err_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The operator request failed. Inspect platform events before retrying a mutation.",
        );
    }
    let response = next.run(req).await;
    let http_status = response.status().as_u16();
    let succeeded = response.status().is_success();
    let update =
        sqlx::query("UPDATE void_operator_event SET status = ?, http_status = ? WHERE id = ?")
            .bind(if succeeded { "success" } else { "failed" })
            .bind(i64::from(http_status))
            .bind(&event_id)
            .execute(&state.pool)
            .await;
    let mut response = response;
    if let Ok(value) = HeaderValue::from_str(&event_id) {
        response.headers_mut().insert("x-void-audit-id", value);
    }
    if let Err(error) = update {
        tracing::error!(error = %error, event = %event_id, "operator audit outcome write failed");
        response
            .headers_mut()
            .insert("x-void-audit-status", HeaderValue::from_static("pending"));
    }
    response
}

fn bounded_string(value: Option<&Value>, max: usize, lower: bool) -> Option<String> {
    let raw = value?.as_str()?;
    if raw.trim().is_empty() || raw.chars().count() > max {
        return None;
    }
    let trimmed = raw.trim();
    Some(if lower {
        trimmed.to_lowercase()
    } else {
        trimmed.to_string()
    })
}

fn bounded_exact_string(value: Option<&Value>, max: usize) -> Option<String> {
    let raw = value?.as_str()?;
    if raw.is_empty() || raw.chars().count() > max {
        return None;
    }
    Some(raw.to_string())
}

/// A bounded string array from the body, optionally lowercased and deduped
/// in first-seen order, matching upstream `boundedList` for audit targets.
fn bounded_list(
    value: Option<&Value>,
    max_items: usize,
    max_length: usize,
    lower: bool,
) -> Option<Vec<String>> {
    let items = value?.as_array()?;
    if items.is_empty() || items.len() > max_items {
        return None;
    }
    let mut values: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let bounded = bounded_string(Some(item), max_length, lower)?;
        if !values.contains(&bounded) {
            values.push(bounded);
        }
    }
    Some(values)
}

fn json_target(entries: Vec<(&str, Option<Value>)>) -> String {
    let mut obj = Map::new();
    for (key, value) in entries {
        if let Some(value) = value {
            obj.insert(key.to_string(), value);
        }
    }
    serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".to_string())
}

/// The action-specific, allowlisted audit target. Mirrors the upstream
/// `auditTarget` for the core families; unknown authenticated POSTs record an
/// empty target rather than leaking caller-supplied fields.
fn audit_target(path: &str, body: &Map<String, Value>) -> String {
    let segments: Vec<&str> = path.split('/').collect();
    if segments.first() == Some(&"users") {
        let Some(user_id) = segments.get(1).map(|value| (*value).to_string()) else {
            return String::new();
        };
        if user_id.is_empty() {
            return String::new();
        }
        return match segments.get(2).copied() {
            Some("role") => json_target(vec![
                ("userId", Some(Value::String(user_id))),
                (
                    "role",
                    bounded_exact_string(body.get("role"), 16).map(Value::String),
                ),
            ]),
            Some("plan") => json_target(vec![
                ("userId", Some(Value::String(user_id))),
                (
                    "plan",
                    bounded_string(body.get("plan"), 512, false).map(Value::String),
                ),
            ]),
            Some("suspend") => {
                let reason = match body.get("reason") {
                    None => Some("admin_suspended".to_string()),
                    Some(_) => bounded_string(body.get("reason"), 1000, false),
                };
                json_target(vec![
                    ("userId", Some(Value::String(user_id))),
                    ("reason", reason.map(Value::String)),
                ])
            }
            Some("restore") | Some("delete") => {
                json_target(vec![("userId", Some(Value::String(user_id)))])
            }
            _ => String::new(),
        };
    }
    if segments.first() == Some(&"projects") {
        let Some(project_id) = segments.get(1).map(|value| (*value).to_string()) else {
            return String::new();
        };
        if project_id.is_empty() {
            return String::new();
        }
        return match segments.get(2).copied() {
            Some("owner") => json_target(vec![
                ("projectId", Some(Value::String(project_id))),
                (
                    "userId",
                    bounded_string(body.get("userId"), 512, false).map(Value::String),
                ),
            ]),
            Some("ai-logging") => json_target(vec![
                ("projectId", Some(Value::String(project_id))),
                (
                    "mode",
                    bounded_string(body.get("mode"), 16, false).map(Value::String),
                ),
            ]),
            Some("browser-rate") => {
                let rate = match body.get("rate") {
                    Some(Value::Number(n)) if n.as_i64().is_some() => {
                        Some(Value::Number(n.clone()))
                    }
                    _ => bounded_string(body.get("rate"), 16, false).map(Value::String),
                };
                json_target(vec![
                    ("projectId", Some(Value::String(project_id))),
                    ("rate", rate),
                ])
            }
            Some("delete") | Some("normalize") => {
                json_target(vec![("projectId", Some(Value::String(project_id)))])
            }
            _ => String::new(),
        };
    }
    if segments.first() == Some(&"invitations") {
        if segments.get(1) == Some(&"send") {
            let emails = bounded_list(body.get("emails"), 100, 320, true)
                .map(|values| Value::Array(values.into_iter().map(Value::String).collect()));
            return json_target(vec![("emails", emails)]);
        }
        if segments.get(2) == Some(&"revoke") {
            let raw_id = Value::String(
                segments
                    .get(1)
                    .map(|value| (*value).to_string())
                    .unwrap_or_default(),
            );
            let invitation_id = bounded_string(Some(&raw_id), 512, false);
            return json_target(vec![("invitationId", invitation_id.map(Value::String))]);
        }
    }
    if segments.first() == Some(&"deployments") && segments.get(2) == Some(&"cancel") {
        if let Some(deployment_id) = segments.get(1).filter(|value| !value.is_empty()) {
            return json_target(vec![(
                "deploymentId",
                Some(Value::String((*deployment_id).to_string())),
            )]);
        }
    }
    String::new()
}

pub(super) fn dry_run(body: &Map<String, Value>) -> bool {
    body.get("dryRun").and_then(Value::as_bool).unwrap_or(false)
}

#[allow(clippy::result_large_err)]
pub(super) fn string_field(
    body: &Map<String, Value>,
    key: &str,
    max_length: usize,
    optional: bool,
) -> Result<Option<String>, Response> {
    let value = body.get(key);
    let Some(value) = value else {
        if optional {
            return Ok(None);
        }
        return Err(invalid_argument(format!(
            "{key} must be a nonempty string of at most {max_length} characters."
        )));
    };
    let Some(raw) = value.as_str() else {
        return Err(invalid_argument(format!(
            "{key} must be a nonempty string of at most {max_length} characters."
        )));
    };
    if raw.trim().is_empty() || raw.chars().count() > max_length {
        return Err(invalid_argument(format!(
            "{key} must be a nonempty string of at most {max_length} characters."
        )));
    }
    Ok(Some(raw.trim().to_string()))
}

pub(super) fn preview(action: &str, target: Value, details: Value) -> Value {
    let mut obj = details.as_object().cloned().unwrap_or_default();
    obj.insert("dryRun".to_string(), Value::Bool(true));
    obj.insert("action".to_string(), Value::String(action.to_string()));
    obj.insert("target".to_string(), target);
    Value::Object(obj)
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Page {
    pub page: u64,
    pub limit: u64,
    pub offset: u64,
}

/// Upstream pagination rules: `page` default 1 max 1_000_000, `limit`
/// default 20 max 100; any other shape is a 400 `invalid_argument`.
#[allow(clippy::result_large_err)]
pub(super) fn pagination(query: &HashMap<String, String>) -> Result<Page, Response> {
    #[allow(clippy::result_large_err)]
    fn parse(
        query: &HashMap<String, String>,
        name: &str,
        fallback: u64,
        maximum: u64,
    ) -> Result<u64, Response> {
        let Some(raw) = query.get(name) else {
            return Ok(fallback);
        };
        let valid_shape =
            !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) && !raw.starts_with('0');
        if !valid_shape {
            return Err(invalid_argument(format!(
                "{name} must be an integer between 1 and {maximum}."
            )));
        }
        let Ok(value) = raw.parse::<u64>() else {
            return Err(invalid_argument(format!(
                "{name} must be an integer between 1 and {maximum}."
            )));
        };
        if value > maximum {
            return Err(invalid_argument(format!(
                "{name} must be an integer between 1 and {maximum}."
            )));
        }
        Ok(value)
    }
    let page = parse(query, "page", 1, 1_000_000)?;
    let limit = parse(query, "limit", 20, 100)?;
    Ok(Page {
        page,
        limit,
        offset: (page - 1).saturating_mul(limit),
    })
}

pub(super) fn page_fields(page: Page, total: i64) -> Value {
    let total_u = total.max(0) as u64;
    let total_pages = if total_u == 0 {
        1
    } else {
        total_u.div_ceil(page.limit.max(1))
    };
    json!({
        "page": page.page,
        "limit": page.limit,
        "total": total_u,
        "totalPages": total_pages,
    })
}

/// Record one authority audit row for an applied operator mutation.
pub(super) async fn authority_audit(
    pool: &SqlitePool,
    auth: &OperatorAuth,
    action: &str,
    project_id: Option<&str>,
    target_id: Option<&str>,
    sha: Option<&str>,
    outcome: &str,
) {
    if let Err(error) = authority::write_audit(
        pool,
        &authority::AuditEntry {
            actor_id: auth.access.principal_id.clone(),
            grant_id: auth.access.grant_id.clone(),
            action: action.to_string(),
            project_id: project_id.map(str::to_string),
            target_id: target_id.map(str::to_string),
            sha: sha.map(str::to_string),
            scopes: auth.access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
    {
        tracing::warn!(error = %error, action, "operator authority audit write failed");
    }
}

/// Helper used by handlers that need the JSON response type without importing
/// axum details.
pub(super) fn ok_json(value: Value) -> Response {
    (StatusCode::OK, Json(value)).into_response()
}
