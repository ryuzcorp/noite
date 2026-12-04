//! Typed v2 Replay reads and run lifecycle (Farol SPEC-V2 §7, §10).
//!
//! Thin adapters over [`crate::replay_scenario::service`], the same shared
//! callbacks the MCP tools call, so HTTP and MCP cannot disagree. Payloads
//! are dedicated DTOs; fixtures, bodies, and secrets never cross this
//! boundary in either direction.
//!
//! The one public route is `GET /v2/replay-links/{token}`: a report-link
//! bearer resolves to its redacted diff with no grant, so sticky PR
//! comments and agent handoffs work without runner credentials. It lives in
//! [`public_router`] (merged past the grant middleware, like pairing) while
//! everything else stays behind scoped grants.

use axum::{
    extract::{Extension, Path, Query, State},
    routing::{delete, get, post},
    Json, Router,
};

use crate::api_error::ApiError;
use crate::authority::Access;
use crate::replay_scenario::diff::{StepDiff, TableDiff};
use crate::replay_scenario::service::{self, DiffView, ReportLink, RunSummary, SchemaDump};
use crate::AppState;

/// v2 route table for this module. The parent merges it into the combined
/// `/v2` router under the scoped-grant middleware, which places [`Access`]
/// in `Extension` before these run.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v2/replays", post(start_run_handler))
        .route("/v2/replays/{replay_id}", get(run_status_handler))
        .route("/v2/replays/{replay_id}/diff", get(run_diff_handler))
        .route("/v2/replays/{replay_id}/cancel", post(cancel_run_handler))
        .route("/v2/replays/{replay_id}/links", post(issue_link_handler))
        .route(
            "/v2/replays/{replay_id}/links/{link_id}",
            delete(revoke_link_handler),
        )
        .route(
            "/v2/projects/{project_id}/d1/schema",
            get(dump_schema_handler),
        )
}

/// Public route table: report-link bearers only, no grant. Merged past the
/// grant middleware so readers without runner credentials can open a
/// linked diff.
pub fn public_router() -> Router<AppState> {
    Router::new().route("/v2/replay-links/{token}", get(link_diff_handler))
}

/// OpenAPI surface of this module: REST paths plus the schemas they serve.
/// The parent merges it into the combined v2 document and supplies the
/// shared security scheme and error responses.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        start_run_handler,
        run_status_handler,
        run_diff_handler,
        cancel_run_handler,
        issue_link_handler,
        revoke_link_handler,
        dump_schema_handler,
        link_diff_handler
    ),
    components(schemas(
        service::StartRunBody,
        service::StartRunResult,
        RunSummary,
        service::SideErrorView,
        DiffView,
        ReportLink,
        SchemaDump,
        service::IssueLinkBody,
        StepDiff,
        TableDiff
    ))
)]
pub(super) struct ReplayApi;

#[utoipa::path(
    post,
    path = "/v2/replays",
    request_body = service::StartRunBody,
    responses((status = 200, description = "Queued replay run", body = service::StartRunResult)),
    security(("grant" = []))
)]
async fn start_run_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Json(body): Json<service::StartRunBody>,
) -> Result<Json<service::StartRunResult>, ApiError> {
    service::start_run(&state, &access, body).await.map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/replays/{replay_id}",
    params(("replay_id" = String, Path, description = "Replay run id")),
    responses((status = 200, description = "Run lifecycle and pins", body = RunSummary)),
    security(("grant" = []))
)]
async fn run_status_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(replay_id): Path<String>,
) -> Result<Json<RunSummary>, ApiError> {
    service::run_status(&state, &access, &replay_id)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/replays/{replay_id}/diff",
    params(("replay_id" = String, Path, description = "Replay run id")),
    responses((status = 200, description = "Immutable redacted diff", body = DiffView)),
    security(("grant" = []))
)]
async fn run_diff_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(replay_id): Path<String>,
) -> Result<Json<DiffView>, ApiError> {
    service::run_diff(&state, &access, &replay_id)
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/v2/replays/{replay_id}/cancel",
    params(("replay_id" = String, Path, description = "Replay run id")),
    responses((status = 200, description = "Whether the run moved to cancelled")),
    security(("grant" = []))
)]
async fn cancel_run_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(replay_id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let cancelled = service::cancel_run(&state, &access, &replay_id).await?;
    Ok(Json(serde_json::json!({ "cancelled": cancelled })))
}

#[utoipa::path(
    post,
    path = "/v2/replays/{replay_id}/links",
    params(("replay_id" = String, Path, description = "Replay run id")),
    request_body = service::IssueLinkBody,
    responses((status = 200, description = "Revocable report link", body = ReportLink)),
    security(("grant" = []))
)]
async fn issue_link_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(replay_id): Path<String>,
    Json(body): Json<service::IssueLinkBody>,
) -> Result<Json<ReportLink>, ApiError> {
    service::issue_link(&state, &access, &replay_id, body.ttl_hours)
        .await
        .map(Json)
}

#[utoipa::path(
    delete,
    path = "/v2/replays/{replay_id}/links/{link_id}",
    params(
        ("replay_id" = String, Path, description = "Replay run id"),
        ("link_id" = String, Path, description = "Report link id")
    ),
    responses((status = 200, description = "Whether the link revoked")),
    security(("grant" = []))
)]
async fn revoke_link_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((replay_id, link_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let revoked = service::revoke_link(&state, &access, &replay_id, &link_id).await?;
    Ok(Json(serde_json::json!({ "revoked": revoked })))
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/d1/schema",
    params(
        ("project_id" = String, Path, description = "Project id"),
        service::SchemaQuery
    ),
    responses((status = 200, description = "Live DDL plus applied migrations, no rows", body = SchemaDump)),
    security(("grant" = []))
)]
async fn dump_schema_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<service::SchemaQuery>,
) -> Result<Json<SchemaDump>, ApiError> {
    let database = query.database.unwrap_or_else(|| "DB".to_string());
    service::dump_schema(&state, &access, &project_id, &database)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/replay-links/{token}",
    params(("token" = String, Path, description = "Report link bearer")),
    responses((status = 200, description = "Immutable redacted diff for the linked report", body = DiffView))
)]
async fn link_diff_handler(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Result<Json<DiffView>, ApiError> {
    service::diff_by_token(&state, &token).await.map(Json)
}
