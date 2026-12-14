//! Typed v2 CI reads and run lifecycle (SPEC-V2 §8.1, §10).
//!
//! Thin adapters over [`crate::workflows`], the same functions the (future)
//! MCP tools will call, so HTTP and MCP cannot disagree. Queueing a run pins
//! the SHA and trigger; the tree at that SHA is the workflow authority.
//! Reads need `project:read`; queueing, reruns, policy edits, and migration
//! need `project:deploy` (runs can gate promotion, so they are a deploy
//! input, not a read).

use axum::{
    extract::{Path, Query, State},
    routing::{get, post},
    Extension, Json, Router,
};

use crate::api_error::ApiError;
use crate::authority::{Access, Scope};
use crate::workflows::{self, checks, migrate, run, spec, status};
use crate::AppState;

fn internal(error: impl std::fmt::Display) -> ApiError {
    ApiError::internal(error.to_string())
}

fn require_project_deploy(access: &Access, project_id: &str) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectDeploy, Some(project_id), None) {
        Ok(())
    } else {
        Err(ApiError::forbidden("grant cannot run CI for this project"))
    }
}

fn require_project_read(access: &Access, project_id: &str) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectRead, Some(project_id), None) {
        Ok(())
    } else {
        Err(ApiError::forbidden("project not visible to this grant"))
    }
}

async fn project_lookup(pool: &sqlx::SqlitePool, id: &str) -> Result<crate::models::App, ApiError> {
    crate::db::get_app(pool, id.trim())
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("project not found"))
}

async fn audit(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &str,
    project_id: &str,
    sha: Option<&str>,
    outcome: &str,
) {
    use crate::authority::audit::{write_audit, AuditEntry};
    let entry = AuditEntry {
        actor_id: access.principal_id.clone(),
        grant_id: access.grant_id.clone(),
        action: action.to_string(),
        project_id: Some(project_id.to_string()),
        target_id: None,
        sha: sha.map(str::to_string),
        scopes: access.scopes.clone(),
        outcome: outcome.to_string(),
    };
    if let Err(e) = write_audit(pool, &entry).await {
        tracing::warn!(error = %e, "ci audit write failed");
    }
}

/// v2 route table for this module. The parent merges it into the combined
/// `/api/v1` router under the scoped-grant middleware.
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route(
            "/projects/{project_id}/ci/runs",
            post(queue_run_handler).get(list_runs_handler),
        )
        .farol_route(
            "/projects/{project_id}/ci/runs/{run_id}",
            get(run_status_handler),
        )
        .farol_route(
            "/projects/{project_id}/ci/runs/{run_id}/log",
            get(run_log_handler),
        )
        .farol_route(
            "/projects/{project_id}/ci/runs/{run_id}/rerun",
            post(rerun_handler),
        )
        .farol_route(
            "/projects/{project_id}/ci/runs/{run_id}/cancel",
            post(cancel_run_handler),
        )
        .farol_route(
            "/projects/{project_id}/ci/runs/{run_id}/statuses",
            get(run_statuses_handler),
        )
        .farol_route(
            "/projects/{project_id}/ci/required-checks",
            get(get_checks_handler).post(set_checks_handler),
        )
        .farol_route("/projects/{project_id}/ci/migrate", post(migrate_handler))
}

/// OpenAPI surface of this module.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        queue_run_handler,
        list_runs_handler,
        run_status_handler,
        run_log_handler,
        rerun_handler,
        cancel_run_handler,
        run_statuses_handler,
        get_checks_handler,
        set_checks_handler,
        migrate_handler
    ),
    components(schemas(
        QueueRunBody,
        WorkflowRunView,
        WorkflowRunPage,
        RunLogView,
        CancelView,
        CommitStatusView,
        RequiredChecksView,
        SetChecksBody,
        MigrateBody,
        MigrateView,
        MigrateDiagnosticView
    ))
)]
pub(super) struct WorkflowsApi;

/// `POST /api/v1/projects/{id}/ci/runs` body.
#[derive(Debug, Clone, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QueueRunBody {
    /// 40-char lowercase hex commit SHA to run at (pinned, never a branch).
    pub sha: String,
    /// `push` (default), `local`, `manual`, or `pull_request`.
    #[serde(default)]
    pub trigger: Option<String>,
    /// PR number for `pull_request` runs (required then, ignored otherwise).
    #[serde(default)]
    pub pr_number: Option<i64>,
    /// Idempotency key: retrying with the same key returns the same run.
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// One run as the API serves it.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRunView {
    pub run_id: String,
    pub project_id: String,
    pub sha: String,
    pub trigger: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<i64>,
    /// The commit statuses name: the PR head the run observed, pinned.
    pub commit_sha: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow_name: Option<String>,
    pub jobs: Vec<String>,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conclusion: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn view_from_row(row: &run::WorkflowRun) -> WorkflowRunView {
    WorkflowRunView {
        run_id: row.id.clone(),
        project_id: row.project_id.clone(),
        sha: row.sha.clone(),
        trigger: row.trigger.clone(),
        pr_number: row.pr_number,
        commit_sha: row.commit_sha.clone(),
        workflow_name: row.workflow_name.clone(),
        jobs: row.jobs.clone(),
        status: row.status.as_str().to_string(),
        conclusion: row.conclusion.clone(),
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
    }
}

/// Keyset page of runs, newest first.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRunPage {
    pub runs: Vec<WorkflowRunView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Query shape of `GET .../ci/runs`.
#[derive(Debug, Clone, Default, serde::Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct RunsQuery {
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<u16>,
}

/// `GET .../ci/runs/{id}/log`.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RunLogView {
    pub run_id: String,
    pub status: String,
    pub log: String,
}

/// One derived commit-status payload (names the pinned trigger SHA).
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CommitStatusView {
    pub state: String,
    pub context: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_url: Option<String>,
    /// The SHA every payload in this response names.
    pub sha: String,
}

/// `GET .../ci/required-checks`.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RequiredChecksView {
    pub project_id: String,
    pub checks: Vec<String>,
}

/// `POST .../ci/required-checks` body: comma-separated or array.
#[derive(Debug, Clone, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SetChecksBody {
    #[serde(default)]
    pub checks: Option<Vec<String>>,
    /// Comma-separated alternative when the client cannot send arrays.
    #[serde(default)]
    pub checks_csv: Option<String>,
}

/// `POST .../ci/migrate` body: one GHA workflow document.
#[derive(Debug, Clone, serde::Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MigrateBody {
    pub workflow: String,
}

/// One migration diagnostic.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MigrateDiagnosticView {
    pub path: String,
    pub message: String,
}

/// The migrated `noite.ci.yaml` plus non-fatal warnings.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MigrateView {
    pub yaml: String,
    pub warnings: Vec<MigrateDiagnosticView>,
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/ci/runs",
    responses((status = 200, description = "Queued workflow run", body = WorkflowRunView))
)]
async fn queue_run_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<QueueRunBody>,
) -> Result<Json<WorkflowRunView>, ApiError> {
    let project = project_id.trim().to_string();
    require_project_deploy(&access, &project)?;
    let app = project_lookup(&state.pool, &project).await?;
    workflows::apply_schema(&state.pool)
        .await
        .map_err(internal)?;
    let trigger_raw = body
        .trigger
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let trigger = match trigger_raw {
        None => run::WorkflowTrigger::Manual,
        Some(raw) => run::WorkflowTrigger::parse(raw)
            .ok_or_else(|| ApiError::bad("unknown trigger (push, local, manual, pull_request)"))?,
    };
    if let Some(key) = body
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        let hit: Option<(String,)> = sqlx::query_as(
            "SELECT run_id FROM workflow_idempotency WHERE project_id = ? AND idem_key = ?",
        )
        .bind(&app.id)
        .bind(key)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal)?;
        if let Some((run_id,)) = hit {
            if let Some(row) = run::get_run(&state.pool, &run_id).await.map_err(internal)? {
                return Ok(Json(view_from_row(&row)));
            }
        }
    }
    let run_id = run::queue_run(&state.pool, &app.id, &body.sha, trigger, body.pr_number)
        .await
        .map_err(ApiError::bad)?;
    if let Some(key) = body
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        let now = crate::models::now_iso();
        let _ = sqlx::query(
            "INSERT OR IGNORE INTO workflow_idempotency (project_id, idem_key, run_id, created_at) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(&app.id)
        .bind(key)
        .bind(&run_id)
        .bind(&now)
        .execute(&state.pool)
        .await;
    }
    let row = run::get_run(&state.pool, &run_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::internal("queued run vanished"))?;
    audit(
        &state.pool,
        &access,
        "ci.run.queue",
        &app.id,
        Some(&row.sha),
        "ok",
    )
    .await;
    Ok(Json(view_from_row(&row)))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/ci/runs",
    responses((status = 200, description = "Newest-first run page", body = WorkflowRunPage))
)]
async fn list_runs_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<RunsQuery>,
) -> Result<Json<WorkflowRunPage>, ApiError> {
    let project = project_id.trim().to_string();
    require_project_read(&access, &project)?;
    let app = project_lookup(&state.pool, &project).await?;
    workflows::apply_schema(&state.pool)
        .await
        .map_err(internal)?;
    let limit = query.limit.unwrap_or(20).clamp(1, 100) as i64 + 1;
    let rows: Vec<(String,)> =
        if let Some(cursor) = query.cursor.as_deref().filter(|c| !c.is_empty()) {
            sqlx::query_as(
                "SELECT id FROM workflow_run WHERE project_id = ? AND created_at < ? \
             ORDER BY created_at DESC LIMIT ?",
            )
            .bind(&app.id)
            .bind(cursor)
            .bind(limit)
            .fetch_all(&state.pool)
            .await
            .map_err(internal)?
        } else {
            sqlx::query_as(
                "SELECT id FROM workflow_run WHERE project_id = ? ORDER BY created_at DESC LIMIT ?",
            )
            .bind(&app.id)
            .bind(limit)
            .fetch_all(&state.pool)
            .await
            .map_err(internal)?
        };
    let mut runs = Vec::new();
    for (id,) in rows.iter().take(limit as usize - 1) {
        if let Some(row) = run::get_run(&state.pool, id).await.map_err(internal)? {
            runs.push(view_from_row(&row));
        }
    }
    // One more row than asked means another page: its boundary is the
    // last shown run's created_at (newest-first keyset).
    let next_cursor = (rows.len() as i64 == limit)
        .then(|| runs.last().map(|r| r.created_at.clone()))
        .flatten();
    Ok(Json(WorkflowRunPage { runs, next_cursor }))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/ci/runs/{run_id}",
    responses((status = 200, description = "One run's lifecycle and pins", body = WorkflowRunView))
)]
async fn run_status_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, run_id)): Path<(String, String)>,
) -> Result<Json<WorkflowRunView>, ApiError> {
    let project = project_id.trim().to_string();
    require_project_read(&access, &project)?;
    let app = project_lookup(&state.pool, &project).await?;
    workflows::apply_schema(&state.pool)
        .await
        .map_err(internal)?;
    let row = run::get_run(&state.pool, run_id.trim())
        .await
        .map_err(internal)?;
    match row.filter(|row| row.project_id == app.id) {
        Some(row) => Ok(Json(view_from_row(&row))),
        None => Err(ApiError::not_found("run not found")),
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/ci/runs/{run_id}/log",
    responses((status = 200, description = "One run's bounded log tail", body = RunLogView))
)]
async fn run_log_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, run_id)): Path<(String, String)>,
) -> Result<Json<RunLogView>, ApiError> {
    let project = project_id.trim().to_string();
    require_project_read(&access, &project)?;
    let app = project_lookup(&state.pool, &project).await?;
    workflows::apply_schema(&state.pool)
        .await
        .map_err(internal)?;
    let row = run::get_run(&state.pool, run_id.trim())
        .await
        .map_err(internal)?;
    match row.filter(|row| row.project_id == app.id) {
        Some(row) => Ok(Json(RunLogView {
            run_id: row.id.clone(),
            status: row.status.as_str().to_string(),
            log: row.log.clone(),
        })),
        None => Err(ApiError::not_found("run not found")),
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/ci/runs/{run_id}/rerun",
    responses((status = 200, description = "Fresh attempt with the same inputs", body = WorkflowRunView))
)]
async fn rerun_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, run_id)): Path<(String, String)>,
) -> Result<Json<WorkflowRunView>, ApiError> {
    let project = project_id.trim().to_string();
    require_project_deploy(&access, &project)?;
    let app = project_lookup(&state.pool, &project).await?;
    workflows::apply_schema(&state.pool)
        .await
        .map_err(internal)?;
    let existing = run::get_run(&state.pool, run_id.trim())
        .await
        .map_err(internal)?;
    if existing
        .as_ref()
        .is_some_and(|row| row.project_id != app.id)
    {
        return Err(ApiError::not_found("run not found"));
    }
    let fresh = run::rerun(&state.pool, run_id.trim()).await.map_err(|e| {
        if e == "run not found" {
            ApiError::not_found("run not found")
        } else {
            ApiError::bad(e)
        }
    })?;
    let row = run::get_run(&state.pool, &fresh)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::internal("rerun vanished"))?;
    audit(
        &state.pool,
        &access,
        "ci.run.rerun",
        &app.id,
        Some(&row.sha),
        "ok",
    )
    .await;
    Ok(Json(view_from_row(&row)))
}

/// One cancelled run.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CancelView {
    pub run_id: String,
    pub status: String,
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/ci/runs/{run_id}/cancel",
    responses((status = 200, description = "Cancelled run (terminal rows refuse)", body = CancelView))
)]
async fn cancel_run_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, run_id)): Path<(String, String)>,
) -> Result<Json<CancelView>, ApiError> {
    let project = project_id.trim().to_string();
    require_project_deploy(&access, &project)?;
    let app = project_lookup(&state.pool, &project).await?;
    workflows::apply_schema(&state.pool)
        .await
        .map_err(internal)?;
    let existing = run::get_run(&state.pool, run_id.trim())
        .await
        .map_err(internal)?;
    if existing
        .as_ref()
        .is_some_and(|row| row.project_id != app.id)
    {
        return Err(ApiError::not_found("run not found"));
    }
    let outcome = run::cancel(&state.pool, run_id.trim())
        .await
        .map_err(internal)?;
    match outcome {
        run::TransitionOutcome::Applied => {
            let row = run::get_run(&state.pool, run_id.trim())
                .await
                .map_err(internal)?
                .ok_or_else(|| ApiError::internal("cancelled run vanished"))?;
            audit(
                &state.pool,
                &access,
                "ci.run.cancel",
                &app.id,
                Some(&row.sha),
                "ok",
            )
            .await;
            Ok(Json(CancelView {
                run_id: row.id,
                status: row.status.as_str().to_string(),
            }))
        }
        run::TransitionOutcome::RefusedMissing => Err(ApiError::not_found("run not found")),
        run::TransitionOutcome::RefusedState { .. } => {
            Err(ApiError::bad("only a queued or running run cancels"))
        }
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/ci/runs/{run_id}/statuses",
    responses((status = 200, description = "Derived commit-status payloads for the pinned SHA", body = Vec<CommitStatusView>))
)]
async fn run_statuses_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, run_id)): Path<(String, String)>,
) -> Result<Json<Vec<CommitStatusView>>, ApiError> {
    let project = project_id.trim().to_string();
    require_project_read(&access, &project)?;
    let app = project_lookup(&state.pool, &project).await?;
    workflows::apply_schema(&state.pool)
        .await
        .map_err(internal)?;
    let row = run::get_run(&state.pool, run_id.trim())
        .await
        .map_err(internal)?;
    let Some(row) = row.filter(|row| row.project_id == app.id) else {
        return Err(ApiError::not_found("run not found"));
    };
    let statuses = status::statuses_for_jobs(&row.jobs, row.conclusion.as_deref(), None);
    Ok(Json(
        statuses
            .into_iter()
            .map(|payload| CommitStatusView {
                state: payload.state.as_str().to_string(),
                context: payload.context,
                description: payload.description,
                target_url: payload.target_url,
                sha: row.commit_sha.clone(),
            })
            .collect(),
    ))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/ci/required-checks",
    responses((status = 200, description = "Runner-side required-check policy", body = RequiredChecksView))
)]
async fn get_checks_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Result<Json<RequiredChecksView>, ApiError> {
    let project = project_id.trim().to_string();
    require_project_read(&access, &project)?;
    let app = project_lookup(&state.pool, &project).await?;
    workflows::apply_schema(&state.pool)
        .await
        .map_err(internal)?;
    let list = checks::required_checks(&state.pool, &app.id)
        .await
        .map_err(internal)?;
    Ok(Json(RequiredChecksView {
        project_id: app.id,
        checks: list,
    }))
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/ci/required-checks",
    responses((status = 200, description = "Replaced required-check policy", body = RequiredChecksView))
)]
async fn set_checks_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<SetChecksBody>,
) -> Result<Json<RequiredChecksView>, ApiError> {
    let project = project_id.trim().to_string();
    require_project_deploy(&access, &project)?;
    let app = project_lookup(&state.pool, &project).await?;
    workflows::apply_schema(&state.pool)
        .await
        .map_err(internal)?;
    let mut list = body.checks.unwrap_or_default();
    if let Some(csv) = body
        .checks_csv
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        list.extend(
            csv.split(',')
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty()),
        );
    }
    let normalized = checks::set_required_checks(&state.pool, &app.id, &list)
        .await
        .map_err(ApiError::bad)?;
    audit(
        &state.pool,
        &access,
        "ci.checks.set",
        &app.id,
        None,
        &format!("{} checks", normalized.len()),
    )
    .await;
    Ok(Json(RequiredChecksView {
        project_id: app.id,
        checks: normalized,
    }))
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/ci/migrate",
    responses((status = 200, description = "Migrated noite.ci.yaml plus warnings", body = MigrateView))
)]
async fn migrate_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<MigrateBody>,
) -> Result<Json<MigrateView>, ApiError> {
    let project = project_id.trim().to_string();
    require_project_deploy(&access, &project)?;
    let app = project_lookup(&state.pool, &project).await?;
    if body.workflow.len() > migrate::MAX_GHA_BYTES {
        return Err(ApiError::bad(format!(
            "workflow is {} bytes, max is {}",
            body.workflow.len(),
            migrate::MAX_GHA_BYTES
        )));
    }
    match migrate::translate_gha(&body.workflow) {
        Ok(migrated) => {
            // The migrated text must parse as a standalone workflow before
            // it leaves the runner: a translator bug never ships YAML the
            // runner itself would refuse.
            if let Err(e) = spec::parse_ci_yaml(&migrated.yaml) {
                return Err(ApiError::internal(format!(
                    "migrated workflow does not parse: {e}"
                )));
            }
            audit(&state.pool, &access, "ci.migrate", &app.id, None, "ok").await;
            Ok(Json(MigrateView {
                yaml: migrated.yaml,
                warnings: migrated
                    .warnings
                    .into_iter()
                    .map(|w| MigrateDiagnosticView {
                        path: w.path,
                        message: w.message,
                    })
                    .collect(),
            }))
        }
        Err(migrate::MigrateError::Refused { diagnostics }) => Err(ApiError::bad(format!(
            "github workflow cannot migrate: {}",
            diagnostics
                .iter()
                .map(|d| format!("{}: {}", d.path, d.message))
                .collect::<Vec<_>>()
                .join("; ")
        ))),
        Err(other) => Err(ApiError::bad(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use crate::api::tests::Harness;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    async fn deploy_token(h: &Harness, project: &str) -> String {
        let token = crate::authority::mint_bearer();
        let now = crate::models::now_iso();
        sqlx::query("INSERT INTO principal (id, kind, created_at) VALUES ('op', 'agent', ?)")
            .bind(&now)
            .execute(&h.state.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO grant (id, principal_id, token_digest, scopes, resource_type, project_id, created_at) \
             VALUES ('op-g', 'op', ?, '[\"project:deploy\"]', 'project', ?, ?)",
        )
        .bind(crate::authority::bearer_digest(&token))
        .bind(project)
        .bind(now)
        .execute(&h.state.pool)
        .await
        .unwrap();
        token
    }

    async fn post(
        h: &Harness,
        path: &str,
        token: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let res = h
            .router
            .clone()
            .oneshot(
                Request::post(path)
                    .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 512 * 1024)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    #[tokio::test]
    async fn queue_validates_and_dedups_by_key() {
        let h = Harness::new().await;
        let app = h.seed_app("ci-api").await;
        let token = deploy_token(&h, &app.id).await;
        let sha = "a".repeat(40);
        let (bad, _) = post(
            &h,
            &format!("/api/v1/projects/{}/ci/runs", app.id),
            &token,
            serde_json::json!({"sha": "short"}),
        )
        .await;
        assert_eq!(bad, StatusCode::BAD_REQUEST);
        let body = serde_json::json!({"sha": sha, "trigger": "push", "idempotencyKey": "k1"});
        let (first_status, first) = post(
            &h,
            &format!("/api/v1/projects/{}/ci/runs", app.id),
            &token,
            body.clone(),
        )
        .await;
        assert_eq!(first_status, StatusCode::OK, "{first}");
        assert_eq!(first["sha"], serde_json::Value::from(sha.clone()));
        assert_eq!(first["commitSha"], serde_json::Value::from(sha.clone()));
        let (second_status, second) = post(
            &h,
            &format!("/api/v1/projects/{}/ci/runs", app.id),
            &token,
            body,
        )
        .await;
        assert_eq!(second_status, StatusCode::OK);
        assert_eq!(
            first["runId"], second["runId"],
            "same key returns the same run"
        );
    }

    #[tokio::test]
    async fn checks_round_trip_and_migrate_translates() {
        let h = Harness::new().await;
        let app = h.seed_app("ci-checks").await;
        let token = deploy_token(&h, &app.id).await;
        let (set_status, set) = post(
            &h,
            &format!("/api/v1/projects/{}/ci/required-checks", app.id),
            &token,
            serde_json::json!({"checksCsv": "lint, test"}),
        )
        .await;
        assert_eq!(set_status, StatusCode::OK, "{set}");
        assert_eq!(set["checks"], serde_json::json!(["lint", "test"]));
        let gha = "on: push\njobs:\n  lint:\n    runs-on: ubuntu-latest\n    steps:\n      - run: bun test\n";
        let (mig_status, mig) = post(
            &h,
            &format!("/api/v1/projects/{}/ci/migrate", app.id),
            &token,
            serde_json::json!({"workflow": gha}),
        )
        .await;
        assert_eq!(mig_status, StatusCode::OK, "{mig}");
        assert!(
            mig["yaml"].as_str().unwrap_or("").contains("bun test"),
            "{mig}"
        );
        let (refused, _) = post(
            &h,
            &format!("/api/v1/projects/{}/ci/migrate", app.id),
            &token,
            serde_json::json!({"workflow": "on: push\njobs:\n  a:\n    steps:\n      - uses: docker/setup-buildx@v3\n"}),
        )
        .await;
        assert_eq!(refused, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn run_reads_need_only_project_read() {
        let h = Harness::new().await;
        let app = h.seed_app("ci-reads").await;
        let deploy = deploy_token(&h, &app.id).await;
        let sha = "b".repeat(40);
        let (_, queued) = post(
            &h,
            &format!("/api/v1/projects/{}/ci/runs", app.id),
            &deploy,
            serde_json::json!({"sha": sha}),
        )
        .await;
        let run_id = queued["runId"].as_str().expect("run id").to_string();
        let reader = {
            let token = crate::authority::mint_bearer();
            let now = crate::models::now_iso();
            sqlx::query("INSERT INTO principal (id, kind, created_at) VALUES ('r', 'agent', ?)")
                .bind(&now)
                .execute(&h.state.pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO grant (id, principal_id, token_digest, scopes, resource_type, project_id, created_at) \
                 VALUES ('r-g', 'r', ?, '[\"project:read\"]', 'project', ?, ?)",
            )
            .bind(crate::authority::bearer_digest(&token))
            .bind(&app.id)
            .bind(now)
            .execute(&h.state.pool)
            .await
            .unwrap();
            token
        };
        let res = h
            .router
            .clone()
            .oneshot(
                Request::get(format!("/api/v1/projects/{}/ci/runs/{run_id}", app.id))
                    .header(
                        axum::http::header::AUTHORIZATION,
                        format!("Bearer {reader}"),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        // ...but a reader cannot queue or rerun.
        let (forbidden, _) = post(
            &h,
            &format!("/api/v1/projects/{}/ci/runs/{run_id}/rerun", app.id),
            &reader,
            serde_json::json!({}),
        )
        .await;
        assert_eq!(forbidden, StatusCode::FORBIDDEN);
    }
}
