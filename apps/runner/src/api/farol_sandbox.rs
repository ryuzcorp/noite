//! Typed project-sandbox lifecycle (Farol stack spec §8.2, §10).
//!
//! Thin adapters over the sandbox service, the same shared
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
//! is the pinned SHA the caller asked for, materialized through the host
//! source plane.

use axum::{
    extract::{Extension, Path, Query, State},
    routing::{delete, get, post, put},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::Access;
use crate::sandbox::sandbox_mgr::{ExecStatus, PortGrant, PortView, SandboxView, SweepReport};
use crate::service::sandbox;
use crate::AppState;

/// Route table for this module. The parent merges it into the combined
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
/// The parent merges it into the combined OpenAPI document and supplies the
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
    let project_id = sandbox::set_policy(&state, &access, &project_id, body.enabled).await?;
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
    let (project_id, enabled) = sandbox::get_policy(&state, &access, &project_id).await?;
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
    sandbox::open_sandbox(
        &state,
        &access,
        &project_id,
        &body.sha,
        &body.image,
        body.ttl_seconds,
    )
    .await
    .map(Json)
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
    sandbox::list_sandboxes(&state, &access, &project_id)
        .await
        .map(Json)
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
    sandbox::sandbox_status(&state, &access, &project_id, &sandbox_id)
        .await
        .map(Json)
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
    let reason = body.and_then(|body| body.0.reason);
    sandbox::close_sandbox(&state, &access, &project_id, &sandbox_id, reason)
        .await
        .map(Json)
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
    sandbox::start_exec(
        &state,
        &access,
        &project_id,
        &sandbox_id,
        &body.command,
        body.pty.unwrap_or(false),
    )
    .await
    .map(Json)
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
    sandbox::poll_exec(&state, &access, &project_id, &exec_id)
        .await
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
    sandbox::cancel_exec(&state, &access, &project_id, &exec_id)
        .await
        .map(Json)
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
    let bytes = STANDARD
        .decode(body.content_base64.trim())
        .map_err(|_| ApiError::bad("file content must be base64"))?;
    let written = sandbox::write_file(
        &state,
        &access,
        &project_id,
        &sandbox_id,
        &body.path,
        &bytes,
    )
    .await?;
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
    let bytes = sandbox::read_file(&state, &access, &project_id, &sandbox_id, &query.path).await?;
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
    let PortGrant { bearer, expires_at } = sandbox::grant_port(
        &state,
        &access,
        &project_id,
        &sandbox_id,
        body.port,
        body.ttl_seconds,
    )
    .await?;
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
    sandbox::list_ports(&state, &access, &project_id, &sandbox_id)
        .await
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
    sandbox::revoke_port(&state, &access, &project_id, &sandbox_id, port).await?;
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
        super::sandbox::open_sandbox(
            state,
            access,
            args.project_id.trim(),
            &args.sha,
            &args.image,
            args.ttl_seconds,
        )
        .await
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
        match args.op.trim() {
            "start" => {
                let command = args.command.unwrap_or_default();
                super::sandbox::start_exec(
                    state,
                    access,
                    &project_id,
                    args.sandbox_id.trim(),
                    &command,
                    args.pty.unwrap_or(false),
                )
                .await
            }
            "poll" => {
                let exec_id = args.exec_id.unwrap_or_default();
                super::sandbox::poll_exec(state, access, &project_id, exec_id.trim()).await
            }
            "cancel" => {
                let exec_id = args.exec_id.unwrap_or_default();
                super::sandbox::cancel_exec(state, access, &project_id, exec_id.trim()).await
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
        match args.op.trim() {
            "grant" => {
                let port = args
                    .port
                    .ok_or_else(|| ApiError::bad("sandbox_ports grant needs port"))?;
                let grant = super::sandbox::grant_port(
                    state,
                    access,
                    &project_id,
                    args.sandbox_id.trim(),
                    port,
                    args.ttl_seconds,
                )
                .await?;
                Ok(serde_json::json!({
                    "port": port,
                    "grant": grant.bearer,
                    "expiresAt": grant.expires_at,
                }))
            }
            "list" => {
                let ports =
                    super::sandbox::list_ports(state, access, &project_id, args.sandbox_id.trim())
                        .await?;
                serde_json::to_value(&ports).map_err(|e| ApiError::internal(e.to_string()))
            }
            "revoke" => {
                let port = args
                    .port
                    .ok_or_else(|| ApiError::bad("sandbox_ports revoke needs port"))?;
                super::sandbox::revoke_port(
                    state,
                    access,
                    &project_id,
                    args.sandbox_id.trim(),
                    port,
                )
                .await?;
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
    use crate::authority::{self, grants::NewGrant, Scope};
    use crate::models::new_id;
    use crate::sandbox::sandbox_mgr;
    use crate::service::sandbox::{project_scope, require_sandbox};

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
        let (tip_tx, _tip_rx) = crate::git::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
        AppState {
            pool: pool.clone(),
            config: std::sync::Arc::new(cfg),
            procs: crate::fleet::supervisor::new_procs(),
            logs: crate::telemetry::logs::new_state(),
            deploying: crate::deploy::new_deploying(),
            log_notify,
            wal: crate::git::git_store::build_wal(&crate::config::config_for_tests()),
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
