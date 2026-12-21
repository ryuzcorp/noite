//! Project-sandbox lifecycle (Farol stack spec §8.2, §10): the one
//! implementation behind the sandbox REST routes and the MCP tools, so HTTP
//! and MCP cannot disagree.
//!
//! Every read and write needs the exact `project:sandbox` scope on the
//! project (never implied by `preview`, `replay`, `deploy`, or data
//! scopes), except the opt-in policy write, which needs `instance:admin`.
//! Scope is always checked before existence: a grant that cannot touch a
//! project gets 403 whether or not the row exists, and a sibling project
//! reads another project's workspace as 404, never as a scope oracle. The
//! checkout a workspace opens at is the pinned SHA the caller asked for,
//! materialized through [`crate::deploy::source::checkout_worktree`].

use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::models::App;
use crate::sandbox::sandbox_mgr::{
    self, ExecStatus, OpenRequest, PortGrant, PortView, SandboxManager, SandboxView,
};
use crate::AppState;

fn manager(state: &AppState) -> SandboxManager {
    sandbox_mgr::manager(state.pool.clone(), &state.config)
}

pub(crate) fn require_sandbox(access: &Access, project_id: &str) -> Result<(), ApiError> {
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
pub(crate) async fn project_scope(
    state: &AppState,
    access: &Access,
    project_id: &str,
) -> Result<App, ApiError> {
    crate::service::projects::resolve_scoped_project(
        &state.pool,
        access,
        project_id,
        require_sandbox,
    )
    .await
}

/// Set a project's sandbox opt-in. Needs `instance:admin`; audited.
pub async fn set_policy(
    state: &AppState,
    access: &Access,
    project_id: &str,
    enabled: bool,
) -> Result<String, ApiError> {
    require_admin(access)?;
    let project_id = crate::service::projects::resolve_project(&state.pool, project_id.trim())
        .await?
        .id;
    sandbox_mgr::set_project_opt_in(&state.pool, &project_id, enabled)
        .await
        .map_err(|e| ApiError::internal(format!("sandbox policy store: {}", e)))?;
    audit(
        state,
        access,
        "sandbox.policy",
        Some(project_id.clone()),
        None,
        "ok",
    )
    .await;
    Ok(project_id)
}

/// Read a project's sandbox opt-in. Needs `project:sandbox` on the project.
pub async fn get_policy(
    state: &AppState,
    access: &Access,
    project_id: &str,
) -> Result<(String, bool), ApiError> {
    let project_id = project_scope(state, access, project_id).await?.id;
    let enabled = sandbox_mgr::project_opt_in(&state.pool, &project_id)
        .await
        .map_err(|e| ApiError::internal(format!("sandbox policy store: {}", e)))?;
    Ok((project_id, enabled))
}

/// Open a workspace at the pinned SHA. Needs `project:sandbox`; audited.
pub async fn open_sandbox(
    state: &AppState,
    access: &Access,
    project_id: &str,
    sha: &str,
    image: &str,
    ttl_seconds: Option<u64>,
) -> Result<SandboxView, ApiError> {
    let app = project_scope(state, access, project_id).await?;
    let project_id = app.id.clone();
    let mgr = manager(state);
    let config = state.config.clone();
    let pool = state.pool.clone();
    let slug = app.slug.clone();
    let sha = sha.trim().to_string();
    let view = sandbox_mgr::open(
        &mgr,
        &project_id,
        &app.slug,
        OpenRequest {
            sha: sha.clone(),
            image: image.to_string(),
            ttl_seconds,
        },
        &crate::models::now_iso(),
        |dest| {
            let config = config.clone();
            let pool = pool.clone();
            let dest = dest.to_path_buf();
            async move {
                crate::deploy::source::checkout_worktree(&pool, &config, &slug, &sha, &dest)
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

/// Live workspaces of one project. Needs `project:sandbox` on the project.
pub async fn list_sandboxes(
    state: &AppState,
    access: &Access,
    project_id: &str,
) -> Result<Vec<SandboxView>, ApiError> {
    let project_id = project_scope(state, access, project_id).await?.id;
    let mgr = manager(state);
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
    Ok(rows.into_iter().map(SandboxView::from).collect())
}

/// One workspace's lifecycle. Needs `project:sandbox`; a sibling project's
/// workspace reads as 404.
pub async fn sandbox_status(
    state: &AppState,
    access: &Access,
    project_id: &str,
    sandbox_id: &str,
) -> Result<SandboxView, ApiError> {
    let project_id = project_scope(state, access, project_id).await?.id;
    let mgr = manager(state);
    sandbox_mgr::ensure_schema(mgr.pool())
        .await
        .map_err(|e| ApiError::internal(format!("sandbox store: {}", e)))?;
    match sandbox_mgr::get_in_project(mgr.pool(), &project_id, sandbox_id.trim())
        .await
        .map_err(|e| ApiError::internal(format!("sandbox lookup: {}", e)))?
    {
        Some(row) => Ok(SandboxView::from(row)),
        None => Err(ApiError::not_found("sandbox not found")),
    }
}

/// Close a workspace. Needs `project:sandbox`; audited.
pub async fn close_sandbox(
    state: &AppState,
    access: &Access,
    project_id: &str,
    sandbox_id: &str,
    reason: Option<String>,
) -> Result<SandboxView, ApiError> {
    let project_id = project_scope(state, access, project_id).await?.id;
    let mgr = manager(state);
    let reason = reason.unwrap_or_default();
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
    audit(state, access, "sandbox.close", Some(project_id), None, "ok").await;
    Ok(view)
}

/// Start a command in a workspace. Needs `project:sandbox`; audited.
pub async fn start_exec(
    state: &AppState,
    access: &Access,
    project_id: &str,
    sandbox_id: &str,
    command: &str,
    pty: bool,
) -> Result<ExecStatus, ApiError> {
    let project_id = project_scope(state, access, project_id).await?.id;
    let mgr = manager(state);
    let status = sandbox_mgr::start_exec(
        &mgr,
        &project_id,
        sandbox_id.trim(),
        command,
        pty,
        &crate::models::now_iso(),
    )
    .await
    .map_err(|e| api_error(e, "sandbox not found"))?;
    audit(state, access, "sandbox.exec", Some(project_id), None, "ok").await;
    Ok(status)
}

/// Poll a command's output. Needs `project:sandbox` on the project.
pub async fn poll_exec(
    state: &AppState,
    access: &Access,
    project_id: &str,
    exec_id: &str,
) -> Result<ExecStatus, ApiError> {
    let project_id = project_scope(state, access, project_id).await?.id;
    let mgr = manager(state);
    sandbox_mgr::ensure_schema(mgr.pool())
        .await
        .map_err(|e| ApiError::internal(format!("sandbox store: {}", e)))?;
    sandbox_mgr::poll_exec(&mgr, &project_id, exec_id.trim())
        .await
        .map_err(|e| api_error(e, "exec not found"))
}

/// Cancel a running command. Needs `project:sandbox`; audited.
pub async fn cancel_exec(
    state: &AppState,
    access: &Access,
    project_id: &str,
    exec_id: &str,
) -> Result<ExecStatus, ApiError> {
    let project_id = project_scope(state, access, project_id).await?.id;
    let mgr = manager(state);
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

/// Write a file into a workspace. Needs `project:sandbox` on the project.
pub async fn write_file(
    state: &AppState,
    access: &Access,
    project_id: &str,
    sandbox_id: &str,
    path: &str,
    bytes: &[u8],
) -> Result<u64, ApiError> {
    let project_id = project_scope(state, access, project_id).await?.id;
    let mgr = manager(state);
    sandbox_mgr::write_file(
        &mgr,
        &project_id,
        sandbox_id.trim(),
        path,
        bytes,
        &crate::models::now_iso(),
    )
    .await
    .map_err(|e| api_error(e, "sandbox not found"))
}

/// Read a file from a workspace. Needs `project:sandbox` on the project.
pub async fn read_file(
    state: &AppState,
    access: &Access,
    project_id: &str,
    sandbox_id: &str,
    path: &str,
) -> Result<Vec<u8>, ApiError> {
    let project_id = project_scope(state, access, project_id).await?.id;
    let mgr = manager(state);
    sandbox_mgr::read_file(&mgr, &project_id, sandbox_id.trim(), path)
        .await
        .map_err(|e| api_error(e, "file not found"))
}

/// Grant a port on a workspace: the bearer is shown exactly once, never
/// stored. Needs `project:sandbox`; audited.
pub async fn grant_port(
    state: &AppState,
    access: &Access,
    project_id: &str,
    sandbox_id: &str,
    port: u16,
    ttl_seconds: Option<u64>,
) -> Result<PortGrant, ApiError> {
    let project_id = project_scope(state, access, project_id).await?.id;
    let mgr = manager(state);
    let grant = sandbox_mgr::grant_port(
        &mgr,
        &project_id,
        sandbox_id.trim(),
        port,
        ttl_seconds,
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
    Ok(grant)
}

/// Port grants of one workspace (digests only, never bearers). Needs
/// `project:sandbox` on the project.
pub async fn list_ports(
    state: &AppState,
    access: &Access,
    project_id: &str,
    sandbox_id: &str,
) -> Result<Vec<PortView>, ApiError> {
    let project_id = project_scope(state, access, project_id).await?.id;
    let mgr = manager(state);
    sandbox_mgr::list_ports(&mgr, &project_id, sandbox_id.trim())
        .await
        .map_err(|e| api_error(e, "sandbox not found"))
}

/// Revoke a port grant. Needs `project:sandbox`; audited.
pub async fn revoke_port(
    state: &AppState,
    access: &Access,
    project_id: &str,
    sandbox_id: &str,
    port: u16,
) -> Result<(), ApiError> {
    let project_id = project_scope(state, access, project_id).await?.id;
    let mgr = manager(state);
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
        state,
        access,
        "sandbox.port_revoke",
        Some(project_id),
        None,
        "ok",
    )
    .await;
    Ok(())
}
