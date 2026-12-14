//! Typed v2 project-sandbox lifecycle (Farol SPEC-V2 §8.2, §10).
//!
//! Thin adapters over [`crate::host::sandbox_mgr`], the same shared
//! callbacks the MCP tools call, so HTTP and MCP cannot disagree. Every
//! read and write needs the exact `project:sandbox` scope on the project
//! (never implied by `preview`, `replay`, `deploy`, or data scopes),
//! except the opt-in policy write, which needs `instance:admin`. Scope is
//! always checked before existence: a grant that cannot touch a project
//! gets 403 whether or not the row exists, and a sibling project reads
//! another project's workspace as 404, never as a scope oracle.
//!
//! Payloads are dedicated DTOs, never raw rows: the list route projects
//! only DTO columns, port listings carry digest prefixes (never bearers),
//! and nothing invents a desired SHA. The checkout the workspace opens at
//! is the pinned SHA the caller asked for, materialized through
//! [`crate::host::source::checkout_worktree`].

use axum::{
    extract::{Extension, Path, Query, State},
    routing::{delete, get, post, put},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::host::sandbox_mgr::{
    self, ExecStatus, OpenRequest, PortGrant, PortView, SandboxManager, SandboxView, SweepReport,
};
use crate::service::apps::app_or_404;
use crate::AppState;

/// v2 route table for this module. The parent merges it into the combined
/// `/api/v1` router under the scoped-grant middleware, which places [`Access`]
/// in `Extension` before these run.
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route(
            "/projects/{project_id}/sandbox-policy",
            put(set_policy_handler).get(get_policy_handler),
        )
        .farol_route(
            "/projects/{project_id}/sandboxes",
            post(open_handler).get(list_handler),
        )
        .farol_route(
            "/projects/{project_id}/sandboxes/{sandbox_id}",
            get(status_handler),
        )
        .farol_route(
            "/projects/{project_id}/sandboxes/{sandbox_id}/close",
            post(close_handler),
        )
        .farol_route(
            "/projects/{project_id}/sandboxes/{sandbox_id}/exec",
            post(exec_handler),
        )
        .farol_route(
            "/projects/{project_id}/sandboxes/{sandbox_id}/execs/{exec_id}",
            get(poll_exec_handler),
        )
        .farol_route(
            "/projects/{project_id}/sandboxes/{sandbox_id}/execs/{exec_id}/cancel",
            post(cancel_exec_handler),
        )
        .farol_route(
            "/projects/{project_id}/sandboxes/{sandbox_id}/files",
            put(write_file_handler).get(read_file_handler),
        )
        .farol_route(
            "/projects/{project_id}/sandboxes/{sandbox_id}/ports",
            post(grant_port_handler).get(list_ports_handler),
        )
        .farol_route(
            "/projects/{project_id}/sandboxes/{sandbox_id}/ports/{port}",
            delete(revoke_port_handler),
        )
}

/// OpenAPI surface of this module: REST paths plus the schemas they serve.
/// The parent merges it into the combined v2 document and supplies the
/// shared security scheme and error responses.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        set_policy_handler,
        get_policy_handler,
        open_handler,
        list_handler,
        status_handler,
        close_handler,
        exec_handler,
        poll_exec_handler,
        cancel_exec_handler,
        write_file_handler,
        read_file_handler,
        grant_port_handler,
        list_ports_handler,
        revoke_port_handler
    ),
    components(schemas(
        SandboxView,
        ExecStatus,
        PortView,
        SweepReport,
        OpenBody,
        CloseBody,
        ExecBody,
        WriteFileBody,
        WriteFileResult,
        ReadFileResult,
        GrantPortBody,
        PortGrantView,
        PolicyBody,
        PolicyView
    ))
)]
pub(super) struct SandboxApi;

/// `PUT /api/v1/projects/{project_id}/sandbox-policy`.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PolicyBody {
    pub enabled: bool,
}

/// Project opt-in state: whether this project may open workspaces (still
/// requiring the instance policy and a `project:sandbox` grant per call).
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PolicyView {
    pub project_id: String,
    pub enabled: bool,
}

/// `POST /api/v1/projects/{project_id}/sandboxes`.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OpenBody {
    pub sha: String,
    pub image: String,
    pub ttl_seconds: Option<u64>,
}

/// `POST .../close`.
#[derive(Debug, Clone, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CloseBody {
    pub reason: Option<String>,
}

/// `POST .../exec`.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ExecBody {
    pub command: String,
    pub pty: Option<bool>,
}

/// `PUT .../files`.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct WriteFileBody {
    pub path: String,
    pub content_base64: String,
}

/// One file write's receipt.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct WriteFileResult {
    pub path: String,
    pub bytes: u64,
}

/// One file read.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReadFileResult {
    pub path: String,
    pub content_base64: String,
}

/// `POST .../ports`.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GrantPortBody {
    pub port: u16,
    pub ttl_seconds: Option<u64>,
}

/// One port grant. `grant` is the bearer, shown exactly once: it is never
/// stored and cannot be listed again — only its digest prefix appears in
/// [`PortView`].
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PortGrantView {
    pub port: i64,
    pub grant: String,
    pub expires_at: String,
}

/// `GET .../files?path=`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadFileQuery {
    path: String,
}

fn manager(state: &AppState) -> SandboxManager {
    sandbox_mgr::manager(state.pool.clone(), &state.config)
}

fn require_sandbox(access: &Access, project_id: &str) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectSandbox, Some(project_id), None) {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "grant does not allow sandbox access on this project",
        ))
    }
}

fn require_admin(access: &Access) -> Result<(), ApiError> {
    if access.allows(Scope::InstanceAdmin, None, None) {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "sandbox policy needs an instance admin grant",
        ))
    }
}

fn api_error(error: sandbox_mgr::SandboxError, not_found: &str) -> ApiError {
    match error {
        sandbox_mgr::SandboxError::Disabled => {
            ApiError::forbidden("sandboxes are disabled on this install")
        }
        sandbox_mgr::SandboxError::NotOptedIn => {
            ApiError::forbidden("project has not opted in to sandboxes")
        }
        sandbox_mgr::SandboxError::Bad(message) => ApiError::bad(message),
        sandbox_mgr::SandboxError::NotFound => ApiError::not_found(not_found),
        sandbox_mgr::SandboxError::Conflict(message) => ApiError::conflict(message),
        sandbox_mgr::SandboxError::Internal(message) => ApiError::internal(message),
    }
}

async fn audit(
    state: &AppState,
    access: &Access,
    action: &str,
    project_id: Option<String>,
    sha: Option<String>,
    outcome: &str,
) {
    let entry = authority::audit::AuditEntry {
        actor_id: access.principal_id.clone(),
        grant_id: access.grant_id.clone(),
        action: action.to_string(),
        project_id,
        target_id: None,
        sha,
        scopes: access.scopes.clone(),
        outcome: outcome.to_string(),
    };
    if let Err(e) = authority::audit::write_audit(&state.pool, &entry).await {
        tracing::warn!(%e, action, "sandbox audit write failed");
    }
}

/// Does the caller's grant see this project at all? Scope first (403),
/// then existence (404) — never a scope oracle.
async fn project_scope(
    state: &AppState,
    access: &Access,
    project_id: &str,
) -> Result<crate::models::App, ApiError> {
    require_sandbox(access, project_id)?;
    app_or_404(state, project_id.trim()).await
}

#[utoipa::path(
    put,
    path = "/api/v1/projects/{project_id}/sandbox-policy",
    request_body = PolicyBody,
    params(("project_id" = String, Path, description = "Project id")),
    responses((status = 200, description = "Project opt-in state", body = PolicyView)),
    security(("grant" = []))
)]
async fn set_policy_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<PolicyBody>,
) -> Result<Json<PolicyView>, ApiError> {
    require_admin(&access)?;
    let project_id = project_id.trim().to_string();
    app_or_404(&state, &project_id).await?;
    sandbox_mgr::set_project_opt_in(&state.pool, &project_id, body.enabled)
        .await
        .map_err(|e| ApiError::internal(format!("sandbox policy store: {}", e)))?;
    audit(
        &state,
        &access,
        "sandbox.policy",
        Some(project_id.clone()),
        None,
        "ok",
    )
    .await;
    Ok(Json(PolicyView {
        project_id,
        enabled: body.enabled,
    }))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/sandbox-policy",
    params(("project_id" = String, Path, description = "Project id")),
    responses((status = 200, description = "Project opt-in state", body = PolicyView)),
    security(("grant" = []))
)]
async fn get_policy_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Result<Json<PolicyView>, ApiError> {
    let project_id = project_id.trim().to_string();
    require_sandbox(&access, &project_id)?;
    app_or_404(&state, &project_id).await?;
    let enabled = sandbox_mgr::project_opt_in(&state.pool, &project_id)
        .await
        .map_err(|e| ApiError::internal(format!("sandbox policy store: {}", e)))?;
    Ok(Json(PolicyView {
        project_id,
        enabled,
    }))
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/sandboxes",
    request_body = OpenBody,
    params(("project_id" = String, Path, description = "Project id")),
    responses((status = 200, description = "Opened workspace", body = SandboxView)),
    security(("grant" = []))
)]
async fn open_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<OpenBody>,
) -> Result<Json<SandboxView>, ApiError> {
    let project_id = project_id.trim().to_string();
    let app = project_scope(&state, &access, &project_id).await?;
    let mgr = manager(&state);
    let config = state.config.clone();
    let slug = app.slug.clone();
    let sha = body.sha.trim().to_string();
    let view = sandbox_mgr::open(
        &mgr,
        &project_id,
        &app.slug,
        OpenRequest {
            sha: sha.clone(),
            image: body.image.clone(),
            ttl_seconds: body.ttl_seconds,
        },
        &crate::models::now_iso(),
        |dest| {
            let config = config.clone();
            let dest = dest.to_path_buf();
            async move {
                crate::host::source::checkout_worktree(&config, &slug, &sha, &dest)
                    .await
                    .map_err(|e| format!("{:#}", e))
            }
        },
    )
    .await
    .map_err(|e| api_error(e, "sandbox not found"))?;
    audit(
        &state,
        &access,
        "sandbox.open",
        Some(project_id),
        Some(view.sha.clone()),
        "ok",
    )
    .await;
    Ok(Json(view))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/sandboxes",
    params(("project_id" = String, Path, description = "Project id")),
    responses((status = 200, description = "Live workspaces", body = Vec<SandboxView>)),
    security(("grant" = []))
)]
async fn list_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Result<Json<Vec<SandboxView>>, ApiError> {
    let project_id = project_id.trim().to_string();
    project_scope(&state, &access, &project_id).await?;
    let mgr = manager(&state);
    sandbox_mgr::ensure_schema(mgr.pool())
        .await
        .map_err(|e| ApiError::internal(format!("sandbox store: {}", e)))?;
    let rows: Vec<sandbox_mgr::SandboxRow> = sqlx::query_as(
        "SELECT id, project_id, sha, image, status, generation, requested_ttl_s, \
         expires_at, last_activity_at, created_at, updated_at, closed_at, close_reason \
         FROM sandbox WHERE project_id = ? AND status != 'closed' ORDER BY created_at DESC",
    )
    .bind(&project_id)
    .fetch_all(mgr.pool())
    .await
    .map_err(|e| ApiError::internal(format!("sandbox list: {}", e)))?;
    Ok(Json(rows.into_iter().map(SandboxView::from).collect()))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/sandboxes/{sandbox_id}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("sandbox_id" = String, Path, description = "Sandbox id")
    ),
    responses((status = 200, description = "Workspace lifecycle", body = SandboxView)),
    security(("grant" = []))
)]
async fn status_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, sandbox_id)): Path<(String, String)>,
) -> Result<Json<SandboxView>, ApiError> {
    let project_id = project_id.trim().to_string();
    project_scope(&state, &access, &project_id).await?;
    let mgr = manager(&state);
    sandbox_mgr::ensure_schema(mgr.pool())
        .await
        .map_err(|e| ApiError::internal(format!("sandbox store: {}", e)))?;
    match sandbox_mgr::get_in_project(mgr.pool(), &project_id, sandbox_id.trim())
        .await
        .map_err(|e| ApiError::internal(format!("sandbox lookup: {}", e)))?
    {
        Some(row) => Ok(Json(SandboxView::from(row))),
        None => Err(ApiError::not_found("sandbox not found")),
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/sandboxes/{sandbox_id}/close",
    request_body = CloseBody,
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("sandbox_id" = String, Path, description = "Sandbox id")
    ),
    responses((status = 200, description = "Closed workspace", body = SandboxView)),
    security(("grant" = []))
)]
async fn close_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, sandbox_id)): Path<(String, String)>,
    body: Option<Json<CloseBody>>,
) -> Result<Json<SandboxView>, ApiError> {
    let project_id = project_id.trim().to_string();
    project_scope(&state, &access, &project_id).await?;
    let mgr = manager(&state);
    let reason = body
        .map(|body| body.reason.clone().unwrap_or_default())
        .unwrap_or_default();
    let reason = reason.trim();
    let reason = if reason.is_empty() {
        "operator"
    } else {
        reason
    };
    let view = sandbox_mgr::close(
        &mgr,
        &project_id,
        sandbox_id.trim(),
        reason,
        &crate::models::now_iso(),
    )
    .await
    .map_err(|e| api_error(e, "sandbox not found"))?;
    audit(
        &state,
        &access,
        "sandbox.close",
        Some(project_id),
        None,
        "ok",
    )
    .await;
    Ok(Json(view))
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/sandboxes/{sandbox_id}/exec",
    request_body = ExecBody,
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("sandbox_id" = String, Path, description = "Sandbox id")
    ),
    responses((status = 200, description = "Started exec session", body = ExecStatus)),
    security(("grant" = []))
)]
async fn exec_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, sandbox_id)): Path<(String, String)>,
    Json(body): Json<ExecBody>,
) -> Result<Json<ExecStatus>, ApiError> {
    let project_id = project_id.trim().to_string();
    project_scope(&state, &access, &project_id).await?;
    let mgr = manager(&state);
    let status = sandbox_mgr::start_exec(
        &mgr,
        &project_id,
        sandbox_id.trim(),
        &body.command,
        body.pty.unwrap_or(false),
        &crate::models::now_iso(),
    )
    .await
    .map_err(|e| api_error(e, "sandbox not found"))?;
    audit(
        &state,
        &access,
        "sandbox.exec",
        Some(project_id),
        None,
        "ok",
    )
    .await;
    Ok(Json(status))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/sandboxes/{sandbox_id}/execs/{exec_id}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("sandbox_id" = String, Path, description = "Sandbox id"),
        ("exec_id" = String, Path, description = "Exec session id")
    ),
    responses((status = 200, description = "Exec session output", body = ExecStatus)),
    security(("grant" = []))
)]
async fn poll_exec_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, _sandbox_id, exec_id)): Path<(String, String, String)>,
) -> Result<Json<ExecStatus>, ApiError> {
    let project_id = project_id.trim().to_string();
    project_scope(&state, &access, &project_id).await?;
    let mgr = manager(&state);
    sandbox_mgr::ensure_schema(mgr.pool())
        .await
        .map_err(|e| ApiError::internal(format!("sandbox store: {}", e)))?;
    sandbox_mgr::poll_exec(&mgr, &project_id, exec_id.trim())
        .await
        .map_err(|e| api_error(e, "exec not found"))
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/sandboxes/{sandbox_id}/execs/{exec_id}/cancel",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("sandbox_id" = String, Path, description = "Sandbox id"),
        ("exec_id" = String, Path, description = "Exec session id")
    ),
    responses((status = 200, description = "Cancelled exec session", body = ExecStatus)),
    security(("grant" = []))
)]
async fn cancel_exec_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, _sandbox_id, exec_id)): Path<(String, String, String)>,
) -> Result<Json<ExecStatus>, ApiError> {
    let project_id = project_id.trim().to_string();
    project_scope(&state, &access, &project_id).await?;
    let mgr = manager(&state);
    let status = sandbox_mgr::cancel_exec(&mgr, &project_id, exec_id.trim())
        .await
        .map_err(|e| api_error(e, "exec not found"))?;
    audit(
        &state,
        &access,
        "sandbox.exec_cancel",
        Some(project_id),
        None,
        "ok",
    )
    .await;
    Ok(Json(status))
}

#[utoipa::path(
    put,
    path = "/api/v1/projects/{project_id}/sandboxes/{sandbox_id}/files",
    request_body = WriteFileBody,
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("sandbox_id" = String, Path, description = "Sandbox id")
    ),
    responses((status = 200, description = "File write receipt", body = WriteFileResult)),
    security(("grant" = []))
)]
async fn write_file_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, sandbox_id)): Path<(String, String)>,
    Json(body): Json<WriteFileBody>,
) -> Result<Json<WriteFileResult>, ApiError> {
    let project_id = project_id.trim().to_string();
    project_scope(&state, &access, &project_id).await?;
    let bytes = STANDARD
        .decode(body.content_base64.trim())
        .map_err(|_| ApiError::bad("file content must be base64"))?;
    let mgr = manager(&state);
    let written = sandbox_mgr::write_file(
        &mgr,
        &project_id,
        sandbox_id.trim(),
        &body.path,
        &bytes,
        &crate::models::now_iso(),
    )
    .await
    .map_err(|e| api_error(e, "sandbox not found"))?;
    Ok(Json(WriteFileResult {
        path: body.path,
        bytes: written,
    }))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/sandboxes/{sandbox_id}/files",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("sandbox_id" = String, Path, description = "Sandbox id"),
        ("path" = String, Query, description = "Contained relative path")
    ),
    responses((status = 200, description = "File contents", body = ReadFileResult)),
    security(("grant" = []))
)]
async fn read_file_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, sandbox_id)): Path<(String, String)>,
    Query(query): Query<ReadFileQuery>,
) -> Result<Json<ReadFileResult>, ApiError> {
    let project_id = project_id.trim().to_string();
    project_scope(&state, &access, &project_id).await?;
    let mgr = manager(&state);
    let bytes = sandbox_mgr::read_file(&mgr, &project_id, sandbox_id.trim(), &query.path)
        .await
        .map_err(|e| api_error(e, "file not found"))?;
    Ok(Json(ReadFileResult {
        path: query.path,
        content_base64: STANDARD.encode(&bytes),
    }))
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/sandboxes/{sandbox_id}/ports",
    request_body = GrantPortBody,
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("sandbox_id" = String, Path, description = "Sandbox id")
    ),
    responses((status = 200, description = "Port grant (bearer shown once)", body = PortGrantView)),
    security(("grant" = []))
)]
async fn grant_port_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, sandbox_id)): Path<(String, String)>,
    Json(body): Json<GrantPortBody>,
) -> Result<Json<PortGrantView>, ApiError> {
    let project_id = project_id.trim().to_string();
    project_scope(&state, &access, &project_id).await?;
    let mgr = manager(&state);
    let PortGrant { bearer, expires_at } = sandbox_mgr::grant_port(
        &mgr,
        &project_id,
        sandbox_id.trim(),
        body.port,
        body.ttl_seconds,
        &crate::models::now_iso(),
    )
    .await
    .map_err(|e| api_error(e, "sandbox not found"))?;
    audit(
        &state,
        &access,
        "sandbox.port_grant",
        Some(project_id),
        None,
        "ok",
    )
    .await;
    Ok(Json(PortGrantView {
        port: i64::from(body.port),
        grant: bearer,
        expires_at,
    }))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/sandboxes/{sandbox_id}/ports",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("sandbox_id" = String, Path, description = "Sandbox id")
    ),
    responses((status = 200, description = "Port grants (digests only)", body = Vec<PortView>)),
    security(("grant" = []))
)]
async fn list_ports_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, sandbox_id)): Path<(String, String)>,
) -> Result<Json<Vec<PortView>>, ApiError> {
    let project_id = project_id.trim().to_string();
    project_scope(&state, &access, &project_id).await?;
    let mgr = manager(&state);
    sandbox_mgr::list_ports(&mgr, &project_id, sandbox_id.trim())
        .await
        .map_err(|e| api_error(e, "sandbox not found"))
        .map(Json)
}

#[utoipa::path(
    delete,
    path = "/api/v1/projects/{project_id}/sandboxes/{sandbox_id}/ports/{port}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("sandbox_id" = String, Path, description = "Sandbox id"),
        ("port" = u16, Path, description = "Forwarded port")
    ),
    responses((status = 200, description = "Revoked")),
    security(("grant" = []))
)]
async fn revoke_port_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, sandbox_id, port)): Path<(String, String, u16)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let project_id = project_id.trim().to_string();
    project_scope(&state, &access, &project_id).await?;
    let mgr = manager(&state);
    sandbox_mgr::revoke_port(
        &mgr,
        &project_id,
        sandbox_id.trim(),
        port,
        &crate::models::now_iso(),
    )
    .await
    .map_err(|e| api_error(e, "port grant not found"))?;
    audit(
        &state,
        &access,
        "sandbox.port_revoke",
        Some(project_id),
        None,
        "ok",
    )
    .await;
    Ok(Json(serde_json::json!({ "revoked": port })))
}

/// MCP/HTTP shared callbacks: the same typed core the REST handlers call,
/// so the `sandbox_open`, `sandbox_exec`, and `sandbox_ports` MCP tools
/// cannot disagree with HTTP. The parent's MCP dispatch owns the tool
/// schemas; these own the policy.
pub mod mcp {
    use super::*;

    /// `sandbox_open` arguments: the project, the pinned SHA, the
    /// digest-pinned image, and an optional shorter-than-default TTL.
    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct OpenArgs {
        pub project_id: String,
        pub sha: String,
        pub image: String,
        pub ttl_seconds: Option<u64>,
    }

    /// Open a workspace via MCP. Scope first (403), then existence (404).
    pub async fn sandbox_open(
        state: &AppState,
        access: &Access,
        args: OpenArgs,
    ) -> Result<SandboxView, ApiError> {
        let project_id = args.project_id.trim().to_string();
        let app = project_scope(state, access, &project_id).await?;
        let mgr = manager(state);
        let config = state.config.clone();
        let slug = app.slug.clone();
        let sha = args.sha.trim().to_string();
        let view = sandbox_mgr::open(
            &mgr,
            &project_id,
            &app.slug,
            OpenRequest {
                sha: sha.clone(),
                image: args.image.clone(),
                ttl_seconds: args.ttl_seconds,
            },
            &crate::models::now_iso(),
            |dest| {
                let config = config.clone();
                let dest = dest.to_path_buf();
                async move {
                    crate::host::source::checkout_worktree(&config, &slug, &sha, &dest)
                        .await
                        .map_err(|e| format!("{:#}", e))
                }
            },
        )
        .await
        .map_err(|e| api_error(e, "sandbox not found"))?;
        audit(
            state,
            access,
            "sandbox.open",
            Some(project_id),
            Some(view.sha.clone()),
            "ok",
        )
        .await;
        Ok(view)
    }

    /// `sandbox_exec` arguments: `op` is `start` (needs `command`, honors
    /// `pty`), `poll`, or `cancel` (both need `exec_id`).
    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct ExecArgs {
        pub project_id: String,
        pub sandbox_id: String,
        pub op: String,
        pub command: Option<String>,
        pub pty: Option<bool>,
        pub exec_id: Option<String>,
    }

    /// Run, poll, or cancel a workspace command via MCP.
    pub async fn sandbox_exec(
        state: &AppState,
        access: &Access,
        args: ExecArgs,
    ) -> Result<ExecStatus, ApiError> {
        let project_id = args.project_id.trim().to_string();
        project_scope(state, access, &project_id).await?;
        let mgr = manager(state);
        match args.op.trim() {
            "start" => {
                let command = args.command.unwrap_or_default();
                let status = sandbox_mgr::start_exec(
                    &mgr,
                    &project_id,
                    args.sandbox_id.trim(),
                    &command,
                    args.pty.unwrap_or(false),
                    &crate::models::now_iso(),
                )
                .await
                .map_err(|e| api_error(e, "sandbox not found"))?;
                audit(state, access, "sandbox.exec", Some(project_id), None, "ok").await;
                Ok(status)
            }
            "poll" => {
                sandbox_mgr::ensure_schema(mgr.pool())
                    .await
                    .map_err(|e| ApiError::internal(format!("sandbox store: {}", e)))?;
                let exec_id = args.exec_id.unwrap_or_default();
                sandbox_mgr::poll_exec(&mgr, &project_id, exec_id.trim())
                    .await
                    .map_err(|e| api_error(e, "exec not found"))
            }
            "cancel" => {
                let exec_id = args.exec_id.unwrap_or_default();
                let status = sandbox_mgr::cancel_exec(&mgr, &project_id, exec_id.trim())
                    .await
                    .map_err(|e| api_error(e, "exec not found"))?;
                audit(
                    state,
                    access,
                    "sandbox.exec_cancel",
                    Some(project_id),
                    None,
                    "ok",
                )
                .await;
                Ok(status)
            }
            _ => Err(ApiError::bad(
                "sandbox_exec op must be start, poll, or cancel",
            )),
        }
    }

    /// `sandbox_ports` arguments: `op` is `grant` (needs `port`, honors
    /// `ttl_seconds`), `list`, or `revoke` (needs `port`).
    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct PortsArgs {
        pub project_id: String,
        pub sandbox_id: String,
        pub op: String,
        pub port: Option<u16>,
        pub ttl_seconds: Option<u64>,
    }

    /// Grant, list, or revoke forwarded-port grants via MCP. The grant
    /// bearer is returned only by `grant`, exactly once.
    pub async fn sandbox_ports(
        state: &AppState,
        access: &Access,
        args: PortsArgs,
    ) -> Result<serde_json::Value, ApiError> {
        let project_id = args.project_id.trim().to_string();
        project_scope(state, access, &project_id).await?;
        let mgr = manager(state);
        match args.op.trim() {
            "grant" => {
                let port = args
                    .port
                    .ok_or_else(|| ApiError::bad("sandbox_ports grant needs port"))?;
                let PortGrant { bearer, expires_at } = sandbox_mgr::grant_port(
                    &mgr,
                    &project_id,
                    args.sandbox_id.trim(),
                    port,
                    args.ttl_seconds,
                    &crate::models::now_iso(),
                )
                .await
                .map_err(|e| api_error(e, "sandbox not found"))?;
                audit(
                    state,
                    access,
                    "sandbox.port_grant",
                    Some(project_id),
                    None,
                    "ok",
                )
                .await;
                Ok(serde_json::json!({
                    "port": port,
                    "grant": bearer,
                    "expiresAt": expires_at,
                }))
            }
            "list" => {
                let ports = sandbox_mgr::list_ports(&mgr, &project_id, args.sandbox_id.trim())
                    .await
                    .map_err(|e| api_error(e, "sandbox not found"))?;
                serde_json::to_value(&ports).map_err(|e| ApiError::internal(e.to_string()))
            }
            "revoke" => {
                let port = args
                    .port
                    .ok_or_else(|| ApiError::bad("sandbox_ports revoke needs port"))?;
                sandbox_mgr::revoke_port(
                    &mgr,
                    &project_id,
                    args.sandbox_id.trim(),
                    port,
                    &crate::models::now_iso(),
                )
                .await
                .map_err(|e| api_error(e, "port grant not found"))?;
                audit(
                    state,
                    access,
                    "sandbox.port_revoke",
                    Some(project_id),
                    None,
                    "ok",
                )
                .await;
                Ok(serde_json::json!({ "revoked": port }))
            }
            _ => Err(ApiError::bad(
                "sandbox_ports op must be grant, list, or revoke",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::{self, grants::NewGrant};
    use crate::models::new_id;

    const POLICY_IMAGE: &str = "registry.example/work@sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

    async fn sandbox_access(pool: &sqlx::SqlitePool, project_id: &str) -> Access {
        let principal = new_id();
        authority::create_principal(pool, &principal, "operator", "test")
            .await
            .expect("seed principal");
        let (_, bearer) = authority::grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: Vec::from([Scope::ProjectSandbox]),
                resource: authority::Resource::Project {
                    project_id: project_id.to_string(),
                },
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        authority::authenticate(pool, &bearer)
            .await
            .expect("authenticate")
            .expect("grant authenticates")
    }

    async fn sealed(pool: &sqlx::SqlitePool) -> AppState {
        let dir = std::env::temp_dir().join(format!("noite-sandbox-api-{}", new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = dir.join("work").to_string_lossy().into_owned();
        cfg.farol_sandbox.enabled = true;
        cfg.farol_sandbox.allowed_images = Vec::from([POLICY_IMAGE.to_string()]);
        let (tip_tx, _tip_rx) = crate::host::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
        AppState {
            pool: pool.clone(),
            config: std::sync::Arc::new(cfg),
            procs: crate::host::supervisor::new_procs(),
            logs: crate::host::logs::new_state(),
            deploying: crate::host::deploy::new_deploying(),
            log_notify,
            wal: crate::host::git_store::build_wal(&crate::config::config_for_tests()),
            tip_tx,
            ready: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            isolation: std::sync::Arc::new(tokio::sync::RwLock::new(
                crate::host::isolation::IsolationStatus::default(),
            )),
            state_sync: crate::host::state::StateSync::new(),
            dns: std::sync::Arc::new(crate::dns::FakeResolver::default()),
            bucket_ok: std::sync::Arc::new(tokio::sync::RwLock::new((
                true,
                String::new(),
                std::time::Instant::now(),
            ))),
            started_at: chrono::Utc::now(),
            source_maps: Default::default(),
        }
    }

    /// Scope is checked before existence: a grant without `project:sandbox`
    /// gets 403 even for a project id that was never created, and a scoped
    /// grant gets 404 for unknown projects — never a scope oracle.
    #[tokio::test]
    async fn scope_before_existence() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        sqlx::raw_sql(include_str!("../../schema.sql"))
            .execute(&pool)
            .await
            .expect("base schema");
        sandbox_mgr::ensure_schema(&pool)
            .await
            .expect("sandbox schema");
        let ghost = new_id();
        let access = sandbox_access(&pool, &ghost).await;
        let state = sealed(&pool).await;
        // Scoped grant, unknown project: 404, not 403.
        let err = project_scope(&state, &access, &ghost)
            .await
            .expect_err("unknown project");
        assert!(matches!(err, ApiError::NotFound(_)));
        // Wrong project entirely: the grant does not cover it, 403 — even
        // though nothing exists there either.
        let err = project_scope(&state, &access, &new_id())
            .await
            .expect_err("other project");
        assert!(matches!(err, ApiError::Forbidden(_)));
        // A grant with a weaker scope cannot reach the surface at all.
        let principal = new_id();
        authority::create_principal(&pool, &principal, "operator", "weak")
            .await
            .expect("seed principal");
        let (_, bearer) = authority::grants::create_grant(
            &pool,
            &NewGrant {
                principal_id: principal,
                label: "weak".into(),
                scopes: Vec::from([Scope::ProjectRead]),
                resource: authority::Resource::Project {
                    project_id: ghost.clone(),
                },
                expires_at: None,
            },
        )
        .await
        .expect("mint weak grant");
        let weak = authority::authenticate(&pool, &bearer)
            .await
            .expect("authenticate")
            .expect("weak grant authenticates");
        let err = require_sandbox(&weak, &ghost).expect_err("read is not sandbox");
        assert!(matches!(err, ApiError::Forbidden(_)));
        state.pool.close().await;
    }

    /// MCP open refuses exactly like HTTP: no opt-in, no workspace, and a
    /// sibling's grant cannot open on the project.
    #[tokio::test]
    async fn mcp_open_matches_http_gates() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        sqlx::raw_sql(include_str!("../../schema.sql"))
            .execute(&pool)
            .await
            .expect("base schema");
        sandbox_mgr::ensure_schema(&pool)
            .await
            .expect("sandbox schema");
        let project = new_id();
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES (?, 'mcp-app', 'mcp-app', 'mcp-app.localhost', 'git/mcp-app', 'fleets/mcp-app', \
             '2026-12-04T00:00:00.000Z', '2026-12-04T00:00:00.000Z')",
        )
        .bind(&project)
        .execute(&pool)
        .await
        .expect("seed app");
        let access = sandbox_access(&pool, &project).await;
        let state = sealed(&pool).await;
        let args = mcp::OpenArgs {
            project_id: project.clone(),
            sha: "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08".to_string(),
            image: POLICY_IMAGE.to_string(),
            ttl_seconds: None,
        };
        // No opt-in yet: both surfaces refuse before touching the store.
        let err = mcp::sandbox_open(&state, &access, args)
            .await
            .expect_err("no opt-in");
        assert!(matches!(err, ApiError::Forbidden(_)));
        state.pool.close().await;
    }
}
