//! Typed v2 project and deployment reads (Farol SPEC-V2 §4, §10).
//!
//! Four read-only routes over the projects already stored in runner SQLite:
//! `GET /v2/projects`, `GET /v2/projects/{project_id}`,
//! `GET /v2/projects/{project_id}/deployments/{deployment_id}` and the same
//! attempt's `/log`. Every read needs `Scope::ProjectRead` on the project;
//! the attempt reads additionally pin the row to the project
//! (`target.app_id`): a missing row and a row owned by another project both
//! read as 404, so one project can never observe another's attempts.
//!
//! The same typed reads back the MCP tools (`list_projects`, `get_project`,
//! `deploy_status`, `deploy_log`): the REST handlers below are thin adapters
//! over the shared callbacks, so HTTP and MCP cannot disagree. Payloads are
//! dedicated DTOs, never raw [`crate::models::App`]: the list query projects
//! only DTO columns (no fleet buckets, git prefixes, keys, import sources,
//! or deployed configs), and nothing invents a desired SHA. Attempt fields
//! report the actual persisted target lifecycle (`TargetDeployStatus`).
//!
//! Scope is verified before any existence lookup: a grant that cannot read
//! a project gets 403 whether or not the row exists, so scope failures are
//! never a project oracle. Listing branches on [`Resource`]: an
//! instance-scoped grant pages the whole table through a bounded keyset
//! (`WHERE slug > ? ORDER BY slug LIMIT limit+1`), a project-scoped grant
//! narrows to its single project row, and a target-scoped grant sees an
//! empty list (a target grant never confers project-level reads).

use axum::{
    extract::{Path, Query, State},
    routing::{get, post},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::{Access, Resource, Scope};
use crate::models::{AppStatus, DesiredState};
use crate::AppState;

/// Default page size for `GET /v2/projects`.
const DEFAULT_LIMIT: u16 = 50;
/// Hard cap: one page never carries more than this many projects.
const MAX_LIMIT: u16 = 100;

/// The DTO columns of one project row: identity, lifecycle, serving SHA,
/// timestamps. No buckets, prefixes, ports, keys, configs, or secrets.
const PROJECT_COLS: &str = "id, slug, name, status, desired_state, \
     last_deploy_sha AS serving_sha, created_at, updated_at";

/// One app row projected to exactly the columns the v2 DTOs serve.
#[derive(Debug, Clone, sqlx::FromRow)]
struct ProjectRow {
    id: String,
    slug: String,
    name: String,
    status: String,
    desired_state: String,
    serving_sha: Option<String>,
    created_at: String,
    updated_at: String,
}

/// A project as the v2 API serves it: identity plus the actual persisted
/// lifecycle. `serving_sha` is the SHA the production target serves; it is
/// `None` before the first successful deploy and whenever the app is
/// stopped (desired or observed) — a stopped app's last SHA is history, not
/// what serves.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    /// Stable project id (`app.id`).
    pub id: String,
    /// DNS-safe handle (`app.slug`); the keyset pagination cursor.
    pub slug: String,
    /// Display name.
    pub name: String,
    /// Observed lifecycle (`AppStatus`: `pending`, `provisioned`,
    /// `importing`, `error`, `building`, `deploying`, `running`,
    /// `sleeping`, `stopped`, `failed`).
    pub status: String,
    /// Operator intent (`DesiredState`: `running` or `stopped`).
    pub desired_state: String,
    /// SHA the production target currently serves; `None` before the first
    /// successful deploy and while the app is stopped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serving_sha: Option<String>,
    /// Row creation time (ISO-8601 UTC).
    pub created_at: String,
    /// Last row update (ISO-8601 UTC).
    pub updated_at: String,
}

/// One unified-target deployment attempt's outcome line. Finished attempts
/// never change, so callers may cache this by attempt id. The text is the
/// attempt's own one-line close reason (`ERROR: …`); attempts still in
/// flight or closed without one read an empty log.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentLog {
    /// Owning project id.
    pub project_id: String,
    /// Attempt row id.
    pub deployment_id: String,
    /// Persisted lifecycle at read time (same vocabulary as
    /// [`TargetAttempt::status`]).
    pub status: String,
    /// The attempt's close reason as an `ERROR:` line, or empty.
    pub log: String,
}

/// One unified-target deployment attempt: the immutable
/// `target_deployment` row `(target, generation, sha, intent)` the
/// pipeline drives to activation. `desired_sha` (what the target wants)
/// and the serving pointer move only through guarded writers.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TargetAttempt {
    /// Attempt row id.
    pub id: String,
    /// Owning project id (`app.id`).
    pub project_id: String,
    /// Owning target row id.
    pub target_id: String,
    /// Target ref: `production`, or `refs/heads/<branch>` for a preview.
    pub source_ref: String,
    /// The target's generation this attempt runs under; a stale
    /// completion (behind `current_generation`) is refused, never routed.
    pub generation: i64,
    /// Commit SHA this attempt drives.
    pub sha: String,
    /// Why the attempt exists (`deploy` | `rollback` | `resume`).
    pub intent: String,
    /// Persisted lifecycle (`queued`, `building`, `checking`, `staging`,
    /// `migrating`, `activating`, `serving`, `superseded`, `failed`,
    /// `cancelled`, `stopped`).
    pub status: String,
    /// One-line close reason of a terminal attempt; `None` while in flight
    /// and on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Row creation time (ISO-8601 UTC).
    pub created_at: String,
    /// Last row update (ISO-8601 UTC).
    pub updated_at: String,
}

/// `POST /v2/projects/{id}/deployments` body: which commit to drive on
/// the production target, why, and the key that makes a retry safe.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TriggerDeploymentBody {
    /// Full 40-char lowercase hex commit SHA.
    pub sha: String,
    /// `deploy` (default) or `resume`; `rollback` lives on its own
    /// endpoint so the rejected tip is always pinned first.
    #[serde(default)]
    pub intent: Option<String>,
    /// Idempotency key: retrying with the same key returns the same
    /// attempt instead of queueing a second one.
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// `POST /v2/projects/{id}/rollback` body: the SHA to restore. The
/// currently serving SHA is pinned as the rejected tip first, so
/// reconciliation cannot redeploy it while the rollback runs.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TriggerRollbackBody {
    /// Full 40-char lowercase hex commit SHA to serve again.
    pub sha: String,
}

/// `GET /v2/projects/{id}/sync-status`: the GitHub observe loop's own
/// read surface — when the tip was last observed through the API, how far
/// behind the mirror is while deliveries wait, the blocking error when
/// the loop is parked, and the production target's committed pointers.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSyncStatus {
    /// Project id.
    pub project_id: String,
    /// When the tip was last observed through the API; `None` while the
    /// loop is parked or nothing was ever observed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_observed_at: Option<String>,
    /// Last observed tip SHA, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_tip_sha: Option<String>,
    /// Seconds between now and the oldest unreconciled delivery; 0 when
    /// nothing waits.
    pub mirror_lag_s: i64,
    /// Why the loop is parked (missing App credentials, unreachable API),
    /// if anything.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocking_error: Option<String>,
    /// Deliveries still owed reconciliation.
    pub pending_deliveries: i64,
    /// SHA the production target wants, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired_sha: Option<String>,
    /// SHA the production target serves; `None` before the first
    /// activation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serving_sha: Option<String>,
    /// The target's generation fence.
    pub current_generation: i64,
}

/// Keyset page of [`Project`]: `next_cursor` carries the next page's
/// `cursor`, and is `None` when this page is the last one.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectPage {
    /// Projects in slug order, at most the requested limit.
    pub projects: Vec<Project>,
    /// Cursor for the next page, if more visible projects remain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Query shape of `GET /v2/projects`.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct PageRequest {
    /// Last slug of the previous page; absent/empty starts from the first
    /// visible project.
    #[serde(default)]
    #[param(required = false)]
    pub cursor: Option<String>,
    /// Max projects to return; defaults to 50, clamps to 1–100.
    #[serde(default)]
    #[param(required = false, minimum = 1, maximum = 100)]
    pub limit: Option<u16>,
}

impl PageRequest {
    fn effective_limit(&self) -> usize {
        self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as usize
    }

    fn effective_cursor(&self) -> Option<&str> {
        self.cursor.as_deref().filter(|cursor| !cursor.is_empty())
    }
}

/// v2 route table for this module. The parent merges it into the combined
/// `/v2` router; it carries no auth of its own — the runner's scoped-grant
/// middleware places [`Access`] in `Extension` before these run.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v2/projects", get(list_projects_handler))
        .route("/v2/projects/{project_id}", get(get_project_handler))
        .route(
            "/v2/projects/{project_id}/deployments/{deployment_id}",
            get(deployment_status_handler),
        )
        .route(
            "/v2/projects/{project_id}/deployments/{deployment_id}/log",
            get(deployment_log_handler),
        )
        .route(
            "/v2/projects/{project_id}/deployments",
            post(trigger_deployment_handler),
        )
        .route(
            "/v2/projects/{project_id}/rollback",
            post(rollback_target_handler),
        )
        .route(
            "/v2/projects/{project_id}/sync-status",
            get(project_sync_status_handler),
        )
}

/// OpenAPI surface of this module: REST paths plus the schemas they serve.
/// The parent merges it into the combined v2 document and supplies the
/// shared security scheme and error responses. (`PageRequest` is query
/// params only, so it stays out of the schema components.)
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        list_projects_handler,
        get_project_handler,
        deployment_status_handler,
        deployment_log_handler,
        trigger_deployment_handler,
        rollback_target_handler,
        project_sync_status_handler
    ),
    components(schemas(
        Project,
        ProjectPage,
        DeploymentLog,
        TargetAttempt,
        TriggerDeploymentBody,
        TriggerRollbackBody,
        ProjectSyncStatus
    ))
)]
pub(super) struct ProjectApi;

/// MCP/HTTP shared read: the projects this grant may see, keyset-paginated.
/// An instance grant pages the whole table; a project grant narrows to its
/// single row; a target grant sees an empty list.
pub async fn list_projects(
    state: &AppState,
    access: &Access,
    page: PageRequest,
) -> Result<ProjectPage, ApiError> {
    let limit = page.effective_limit();
    match &access.resource {
        Resource::Instance => {
            require_instance_read(access)?;
            keyset_page(&state.pool, page.effective_cursor(), limit).await
        }
        Resource::Project { project_id } => {
            require_project_read(access, project_id)?;
            match project_lookup(&state.pool, project_id).await {
                Ok(row) => Ok(paginate(
                    vec![project_from_row(&row)],
                    page.effective_cursor(),
                    limit,
                )),
                Err(ApiError::NotFound(_)) => Ok(ProjectPage {
                    projects: Vec::new(),
                    next_cursor: None,
                }),
                Err(e) => Err(e),
            }
        }
        Resource::Target { .. } => Ok(ProjectPage {
            projects: Vec::new(),
            next_cursor: None,
        }),
    }
}

/// MCP/HTTP shared read: one project by id. Scope first (403), then
/// existence (404).
pub async fn get_project(state: &AppState, access: &Access, id: &str) -> Result<Project, ApiError> {
    let id = id.trim();
    require_project_read(access, id)?;
    Ok(project_from_row(&project_lookup(&state.pool, id).await?))
}

/// MCP/HTTP shared read: one target deployment attempt's persisted status.
/// The row is pinned to the project through its target: an unknown id and
/// an attempt owned by another project both read as not found.
pub async fn deployment_status(
    state: &AppState,
    access: &Access,
    project: &str,
    deployment: &str,
) -> Result<TargetAttempt, ApiError> {
    let project = project.trim();
    require_project_read(access, project)?;
    let app = project_lookup(&state.pool, project).await?;
    target_attempt_lookup(&state.pool, &app.id, deployment).await
}

/// MCP/HTTP shared read: one target deployment attempt's outcome line —
/// the attempt's own close reason, or empty while in flight.
pub async fn deployment_log(
    state: &AppState,
    access: &Access,
    project: &str,
    deployment: &str,
) -> Result<DeploymentLog, ApiError> {
    let project = project.trim();
    require_project_read(access, project)?;
    let app = project_lookup(&state.pool, project).await?;
    let attempt = target_attempt_lookup(&state.pool, &app.id, deployment).await?;
    Ok(DeploymentLog {
        project_id: attempt.project_id,
        deployment_id: attempt.id,
        status: attempt.status,
        log: attempt
            .error
            .map(|error| format!("ERROR: {error}\n"))
            .unwrap_or_default(),
    })
}

/// DDL for the deploy idempotency keys (`POST /v2/projects/{id}/deployments`
/// retry safety): one row per `(project_id, key)` naming the attempt the
/// first request queued. Applied idempotently by the trigger path, so the
/// route never depends on boot ordering.
pub static IDEMPOTENCY_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS deployment_idempotency ( \
     project_id TEXT NOT NULL, \
     idem_key TEXT NOT NULL, \
     deployment_id TEXT NOT NULL, \
     created_at TEXT NOT NULL, \
     PRIMARY KEY (project_id, idem_key) \
 );";

/// Apply the targets and idempotency tables for the trigger paths.
/// Idempotent; safe to run per request next to the guarded writers.
async fn ensure_trigger_schema(pool: &sqlx::SqlitePool) -> Result<(), ApiError> {
    crate::deployment_target::store::apply_schema(pool)
        .await
        .map_err(internal)?;
    sqlx::query(IDEMPOTENCY_SCHEMA)
        .execute(pool)
        .await
        .map_err(internal)?;
    Ok(())
}

fn require_project_deploy(access: &Access, project_id: &str) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectDeploy, Some(project_id), None) {
        Ok(())
    } else {
        Err(ApiError::forbidden("grant cannot deploy this project"))
    }
}

/// A deployable commit SHA: 40 lowercase hex, like the reconciler's tip
/// validation. Reused for the trigger and rollback bodies so a short or
/// malformed SHA fails here instead of queueing an attempt that can never
/// resolve to a commit.
fn valid_trigger_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

fn attempt_from_row(
    project_id: &str,
    source_ref: &str,
    row: &crate::deployment_target::TargetDeployment,
) -> TargetAttempt {
    TargetAttempt {
        id: row.id.clone(),
        project_id: project_id.to_string(),
        target_id: row.target_id.clone(),
        source_ref: source_ref.to_string(),
        generation: row.generation,
        sha: row.sha.clone(),
        intent: row.intent.as_str().to_string(),
        status: row.status.as_str().to_string(),
        error: row.error.clone(),
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
    }
}

/// Best-effort mutation audit: a failure to append never fails the trigger
/// itself (the guarded writers already committed), it only logs.
async fn audit_mutation(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &str,
    project_id: &str,
    target_id: Option<&str>,
    sha: Option<&str>,
    outcome: &str,
) {
    use crate::authority::audit::{write_audit, AuditEntry};
    let entry = AuditEntry {
        actor_id: access.principal_id.clone(),
        grant_id: access.grant_id.clone(),
        action: action.to_string(),
        project_id: Some(project_id.to_string()),
        target_id: target_id.map(str::to_string),
        sha: sha.map(str::to_string),
        scopes: access.scopes.clone(),
        outcome: outcome.to_string(),
    };
    if let Err(e) = write_audit(pool, &entry).await {
        tracing::warn!(%e, action, "deploy mutation audit write failed");
    }
}

/// MCP/HTTP shared mutation: queue one production deployment attempt
/// (`intent` + `sha`, idempotent on the key). Needs `project:deploy` on
/// the project. A repeated idempotency key returns the first attempt; a
/// repeated SHA coalesces onto the in-flight attempt at its generation.
pub async fn trigger_deployment(
    state: &AppState,
    access: &Access,
    project: &str,
    body: TriggerDeploymentBody,
) -> Result<TargetAttempt, ApiError> {
    use crate::deployment_target::{
        advance_desired, ensure_production_target, get_deployment, open_deployment, AdvanceOutcome,
        TargetIntent,
    };
    let project = project.trim();
    require_project_deploy(access, project)?;
    let app = project_lookup(&state.pool, project).await?;
    let sha = body.sha.trim().to_lowercase();
    if !valid_trigger_sha(&sha) {
        return Err(ApiError::bad("sha must be a 40-char hex commit SHA"));
    }
    let intent = match body.intent.as_deref().map(str::trim) {
        None | Some("") | Some("deploy") => TargetIntent::Deploy,
        Some("resume") => TargetIntent::Resume,
        Some("rollback") => {
            return Err(ApiError::bad(
                "rollback needs its own endpoint (the tip is pinned first)",
            ));
        }
        Some(other) => return Err(ApiError::bad(format!("unknown intent {other:?}"))),
    };
    ensure_trigger_schema(&state.pool).await?;
    if let Some(key) = body
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        let hit: Option<(String,)> = sqlx::query_as(
            "SELECT deployment_id FROM deployment_idempotency WHERE project_id = ? AND idem_key = ?",
        )
        .bind(&app.id)
        .bind(key)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal)?;
        if let Some((deployment_id,)) = hit {
            if let Some(row) = get_deployment(&state.pool, &deployment_id)
                .await
                .map_err(internal)?
            {
                return Ok(attempt_from_row(&app.id, "production", &row));
            }
        }
    }
    let target = ensure_production_target(&state.pool, &app.id)
        .await
        .map_err(internal)?;
    let outcome = advance_desired(&state.pool, &target.id, &sha, intent)
        .await
        .map_err(internal)?;
    let (row, outcome_word) =
        match outcome {
            AdvanceOutcome::Advanced {
                deployment_id,
                generation: _,
            } => (
                get_deployment(&state.pool, &deployment_id)
                    .await
                    .map_err(internal)?
                    .ok_or_else(|| ApiError::internal("queued attempt vanished"))?,
                "ok",
            ),
            AdvanceOutcome::CoalescedSameSha { generation } => (
                open_deployment(&state.pool, &target.id, generation)
                    .await
                    .map_err(internal)?
                    .ok_or_else(|| ApiError::internal("coalesced attempt vanished"))?,
                "coalesced",
            ),
            AdvanceOutcome::RefusedPinned { pinned_sha } => {
                audit_mutation(
                    &state.pool,
                    access,
                    "deploy.trigger",
                    &app.id,
                    Some(&target.id),
                    Some(&sha),
                    "refused",
                )
                .await;
                return Err(ApiError::conflict(format!(
                "target is pinned by an operator stop/rollback{}; resume it or push a newer sha",
                pinned_sha.map(|s| format!(" (pinned: {s})")).unwrap_or_default(),
            )));
            }
        };
    if let Some(key) = body
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let _ = sqlx::query(
            "INSERT OR IGNORE INTO deployment_idempotency \
             (project_id, idem_key, deployment_id, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(&app.id)
        .bind(key)
        .bind(&row.id)
        .bind(&now)
        .execute(&state.pool)
        .await;
    }
    audit_mutation(
        &state.pool,
        access,
        "deploy.trigger",
        &app.id,
        Some(&target.id),
        Some(&sha),
        outcome_word,
    )
    .await;
    Ok(attempt_from_row(&app.id, "production", &row))
}

/// MCP/HTTP shared mutation: roll the production target back to `sha`.
/// Pins the currently serving SHA as the rejected tip first, so
/// reconciliation cannot redeploy it while the rollback runs; only a newly
/// observed upstream SHA or an explicit resume clears the pin. Needs
/// `project:deploy` on the project.
pub async fn rollback_target(
    state: &AppState,
    access: &Access,
    project: &str,
    body: TriggerRollbackBody,
) -> Result<TargetAttempt, ApiError> {
    use crate::deployment_target::{
        advance_desired, ensure_production_target, get_deployment, open_deployment, record_pin,
        AdvanceOutcome, PinReason, TargetIntent,
    };
    let project = project.trim();
    require_project_deploy(access, project)?;
    let app = project_lookup(&state.pool, project).await?;
    let sha = body.sha.trim().to_lowercase();
    if !valid_trigger_sha(&sha) {
        return Err(ApiError::bad("sha must be a 40-char hex commit SHA"));
    }
    ensure_trigger_schema(&state.pool).await?;
    let target = ensure_production_target(&state.pool, &app.id)
        .await
        .map_err(internal)?;
    let Some(serving) = target.serving_sha.clone() else {
        return Err(ApiError::conflict("nothing serving to roll back from"));
    };
    if sha == serving {
        return Err(ApiError::conflict(
            "sha already serves; nothing to roll back",
        ));
    }
    record_pin(&state.pool, &target.id, PinReason::Rollback, &serving)
        .await
        .map_err(internal)?;
    let outcome = advance_desired(&state.pool, &target.id, &sha, TargetIntent::Rollback)
        .await
        .map_err(internal)?;
    let (row, outcome_word) =
        match outcome {
            AdvanceOutcome::Advanced { deployment_id, .. } => (
                get_deployment(&state.pool, &deployment_id)
                    .await
                    .map_err(internal)?
                    .ok_or_else(|| ApiError::internal("queued attempt vanished"))?,
                "ok",
            ),
            AdvanceOutcome::CoalescedSameSha { generation } => (
                open_deployment(&state.pool, &target.id, generation)
                    .await
                    .map_err(internal)?
                    .ok_or_else(|| ApiError::internal("coalesced attempt vanished"))?,
                "coalesced",
            ),
            AdvanceOutcome::RefusedPinned { pinned_sha } => {
                audit_mutation(
                    &state.pool,
                    access,
                    "deploy.rollback",
                    &app.id,
                    Some(&target.id),
                    Some(&sha),
                    "refused",
                )
                .await;
                return Err(ApiError::conflict(format!(
                "target is pinned by an operator stop/rollback{}; resume it or push a newer sha",
                pinned_sha.map(|s| format!(" (pinned: {s})")).unwrap_or_default(),
            )));
            }
        };
    audit_mutation(
        &state.pool,
        access,
        "deploy.rollback",
        &app.id,
        Some(&target.id),
        Some(&sha),
        outcome_word,
    )
    .await;
    Ok(attempt_from_row(&app.id, "production", &row))
}

/// MCP/HTTP shared read: the observe loop's status for one project plus
/// the production target's committed pointers. Needs `project:read`.
pub async fn project_sync_status(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<ProjectSyncStatus, ApiError> {
    let project = project.trim();
    require_project_read(access, project)?;
    let app = project_lookup(&state.pool, project).await?;
    let status = crate::host::reconcile::sync_status(&state.pool, &app.id)
        .await
        .map_err(internal)?;
    // Read-only: an unobserved project simply reports no pointers, it
    // never creates its production target row here.
    let pointers: Option<(Option<String>, Option<String>, i64)> = sqlx::query_as(
        "SELECT desired_sha, serving_sha, current_generation FROM deployment_target \
         WHERE app_id = ? AND source_ref = 'production'",
    )
    .bind(&app.id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal)?;
    let (desired_sha, serving_sha, current_generation) = pointers.unwrap_or((None, None, 0));
    Ok(ProjectSyncStatus {
        project_id: app.id,
        last_observed_at: status.last_observed_at,
        last_tip_sha: status.last_tip_sha,
        mirror_lag_s: status.mirror_lag_s,
        blocking_error: status.blocking_error,
        pending_deliveries: status.pending_deliveries,
        desired_sha,
        serving_sha,
        current_generation,
    })
}

/// One keyset page over the whole project table, DTO columns only:
/// `WHERE slug > cursor ORDER BY slug LIMIT limit+1`. Slugs are unique, so
/// the cursor is a stable resume point; a cursor naming a vanished project
/// still positions lexicographically.
async fn keyset_page(
    pool: &sqlx::SqlitePool,
    cursor: Option<&str>,
    limit: usize,
) -> Result<ProjectPage, ApiError> {
    let sql = format!("SELECT {PROJECT_COLS} FROM app WHERE slug > ? ORDER BY slug LIMIT ?");
    let rows: Vec<ProjectRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(cursor.unwrap_or(""))
        .bind((limit + 1) as i64)
        .fetch_all(pool)
        .await
        .map_err(internal)?;
    let has_more = rows.len() > limit;
    let page: Vec<Project> = rows.iter().take(limit).map(project_from_row).collect();
    let next_cursor = has_more
        .then(|| page.last().map(|project| project.slug.clone()))
        .flatten();
    Ok(ProjectPage {
        projects: page,
        next_cursor,
    })
}

/// Load one project row (DTO columns only) or answer 404. Trims the id, so
/// padded path/query input resolves like the v1 reads. Datastore failures
/// fail closed with a generic message; the detail goes to the runner log,
/// never the client.
async fn project_lookup(pool: &sqlx::SqlitePool, id: &str) -> Result<ProjectRow, ApiError> {
    let sql = format!("SELECT {PROJECT_COLS} FROM app WHERE id = ? LIMIT 1");
    let row: Option<ProjectRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id.trim())
        .fetch_optional(pool)
        .await
        .map_err(internal)?;
    row.ok_or_else(|| ApiError::not_found("project not found"))
}

/// Load one target deployment attempt of a project: a missing row and a row
/// owned by another project both read as not found. Previews read here too
/// — ownership is the project, never the target kind.
async fn target_attempt_lookup(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    deployment_id: &str,
) -> Result<TargetAttempt, ApiError> {
    let row = crate::deployment_target::get_deployment(pool, deployment_id.trim())
        .await
        .map_err(internal)?;
    let Some(row) = row else {
        return Err(ApiError::not_found("deployment not found"));
    };
    let target = crate::deployment_target::get_target(pool, &row.target_id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("deployment not found"))?;
    if target.app_id != project_id {
        return Err(ApiError::not_found("deployment not found"));
    }
    Ok(attempt_from_row(project_id, &target.source_ref, &row))
}

fn require_instance_read(access: &Access) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectRead, None, None) {
        Ok(())
    } else {
        Err(ApiError::forbidden("project not visible to this grant"))
    }
}

fn require_project_read(access: &Access, project_id: &str) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectRead, Some(project_id), None) {
        Ok(())
    } else {
        Err(ApiError::forbidden("project not visible to this grant"))
    }
}

/// Slice an access-filtered list into a keyset page. Sorts by `(slug, id)`
/// first, so callers may hand over rows in any order; the cursor positions
/// lexicographically, so a cursor naming a project that has since vanished
/// (or lost visibility) still pages forward correctly.
fn paginate(mut projects: Vec<Project>, cursor: Option<&str>, limit: usize) -> ProjectPage {
    projects.sort_by(|a, b| a.slug.cmp(&b.slug).then(a.id.cmp(&b.id)));
    let start = match cursor {
        Some(cursor) => projects
            .iter()
            .position(|project| project.slug.as_str() > cursor)
            .unwrap_or(projects.len()),
        None => 0,
    };
    let window = &projects[start..];
    let end = window.len().min(limit);
    let page: Vec<Project> = window[..end].to_vec();
    let next_cursor = (window.len() > limit)
        .then(|| page.last().map(|project| project.slug.clone()))
        .flatten();
    ProjectPage {
        projects: page,
        next_cursor,
    }
}

fn project_from_row(row: &ProjectRow) -> Project {
    // A stopped app serves nothing: its last SHA is history, not the
    // current route. Gate on both the operator intent and the observed
    // status, so a stop racing a deploy cannot leak a stale SHA as serving.
    let parked = row.desired_state == DesiredState::Stopped.as_str()
        || row.status == AppStatus::Stopped.as_str();
    Project {
        id: row.id.clone(),
        slug: row.slug.clone(),
        name: row.name.clone(),
        status: row.status.clone(),
        desired_state: row.desired_state.clone(),
        serving_sha: if parked {
            None
        } else {
            row.serving_sha.clone()
        },
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
    }
}

/// Datastore failure mapped for the client: the chain stays in the runner
/// log (with the query context), the body stays a generic 500.
fn internal(e: sqlx::Error) -> ApiError {
    tracing::warn!(error = %format!("{e:#}"), "farol_projects: datastore read failed");
    ApiError::internal("internal error")
}

#[utoipa::path(
    get,
    path = "/v2/projects",
    params(PageRequest),
    responses((status = 200, description = "Visible projects, keyset-paginated", body = ProjectPage)),
    security(("grant" = []))
)]
async fn list_projects_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Query(page): Query<PageRequest>,
) -> Result<Json<ProjectPage>, ApiError> {
    list_projects(&state, &access, page).await.map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}",
    params(("project_id" = String, Path, description = "Project id")),
    responses((status = 200, description = "The project", body = Project)),
    security(("grant" = []))
)]
async fn get_project_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Result<Json<Project>, ApiError> {
    get_project(&state, &access, &project_id).await.map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/deployments/{deployment_id}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("deployment_id" = String, Path, description = "Target deployment attempt id")
    ),
    responses((status = 200, description = "The target deployment attempt", body = TargetAttempt)),
    security(("grant" = []))
)]
async fn deployment_status_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, deployment_id)): Path<(String, String)>,
) -> Result<Json<TargetAttempt>, ApiError> {
    deployment_status(&state, &access, &project_id, &deployment_id)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/deployments/{deployment_id}/log",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("deployment_id" = String, Path, description = "Target deployment attempt id")
    ),
    responses((status = 200, description = "The target attempt's outcome line", body = DeploymentLog)),
    security(("grant" = []))
)]
async fn deployment_log_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, deployment_id)): Path<(String, String)>,
) -> Result<Json<DeploymentLog>, ApiError> {
    deployment_log(&state, &access, &project_id, &deployment_id)
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/v2/projects/{project_id}/deployments",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = TriggerDeploymentBody,
    responses((status = 200, description = "The queued deployment attempt", body = TargetAttempt)),
    security(("grant" = []))
)]
async fn trigger_deployment_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<TriggerDeploymentBody>,
) -> Result<Json<TargetAttempt>, ApiError> {
    trigger_deployment(&state, &access, &project_id, body)
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/v2/projects/{project_id}/rollback",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = TriggerRollbackBody,
    responses((status = 200, description = "The queued rollback attempt", body = TargetAttempt)),
    security(("grant" = []))
)]
async fn rollback_target_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<TriggerRollbackBody>,
) -> Result<Json<TargetAttempt>, ApiError> {
    rollback_target(&state, &access, &project_id, body)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/v2/projects/{project_id}/sync-status",
    params(("project_id" = String, Path, description = "Project id")),
    responses((status = 200, description = "Observe-loop status and committed target pointers", body = ProjectSyncStatus)),
    security(("grant" = []))
)]
async fn project_sync_status_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Result<Json<ProjectSyncStatus>, ApiError> {
    project_sync_status(&state, &access, &project_id)
        .await
        .map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::grants::{self, NewGrant};
    use crate::authority::{self};
    use crate::db;
    use crate::models::{new_id, DeployStatus};

    /// A real grant minted in runner SQLite, authenticated back to an
    /// [`Access`] exactly as the bearer middleware resolves it.
    async fn grant_access(pool: &sqlx::SqlitePool, scopes: &[Scope], resource: Resource) -> Access {
        let principal = new_id();
        authority::create_principal(pool, &principal, "operator", "test")
            .await
            .expect("seed principal");
        let (_, bearer) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: scopes.to_vec(),
                resource,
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

    async fn seed_app(pool: &sqlx::SqlitePool, slug: &str, port: i64) -> ProjectRow {
        let cfg = crate::config::config_for_tests();
        let app = db::create_app(
            pool,
            &cfg,
            db::NewApp {
                name: slug,
                slug,
                user_id: "local",
                subdomain: &format!("{slug}.localhost"),
                listen: port,
                internal: port + 1,
            },
        )
        .await
        .expect("seed app");
        project_lookup(pool, &app.id)
            .await
            .expect("seeded row reads back")
    }

    fn slugs(page: &ProjectPage) -> Vec<&str> {
        page.projects.iter().map(|p| p.slug.as_str()).collect()
    }

    #[test]
    fn page_request_defaults_and_clamps() {
        let defaulted = PageRequest {
            cursor: None,
            limit: None,
        };
        assert_eq!(defaulted.effective_limit(), 50);
        assert_eq!(defaulted.effective_cursor(), None);
        let clamped = PageRequest {
            cursor: Some(String::new()),
            limit: Some(500),
        };
        assert_eq!(clamped.effective_limit(), 100);
        assert_eq!(clamped.effective_cursor(), None);
        let floored = PageRequest {
            cursor: Some("b".into()),
            limit: Some(0),
        };
        assert_eq!(floored.effective_limit(), 1);
        assert_eq!(floored.effective_cursor(), Some("b"));
    }

    #[test]
    fn paginate_slices_by_slug_keyset() {
        let projects = ["c", "a", "b"]
            .iter()
            .map(|slug| Project {
                id: format!("id-{slug}"),
                slug: slug.to_string(),
                name: slug.to_string(),
                status: "running".into(),
                desired_state: "running".into(),
                serving_sha: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .collect::<Vec<_>>();
        // Unordered input still pages in (slug, id) order, one per page.
        let first = paginate(projects.clone(), None, 1);
        assert_eq!(first.projects.len(), 1);
        assert_eq!(first.projects[0].slug, "a");
        let cursor = first.next_cursor.clone().expect("more remain");
        let second = paginate(projects.clone(), Some(&cursor), 10);
        assert_eq!(
            second
                .projects
                .iter()
                .map(|p| p.slug.as_str())
                .collect::<Vec<_>>(),
            ["b", "c"]
        );
        assert_eq!(second.next_cursor, None);
        // A cursor past every slug pages to an empty, terminal page.
        let past_end = paginate(projects, Some("zzz"), 10);
        assert!(past_end.projects.is_empty());
        assert_eq!(past_end.next_cursor, None);
    }

    #[tokio::test]
    async fn project_lookup_trims_ids() {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        let app = seed_app(&pool, "trimmed", 30010).await;
        let found = project_lookup(&pool, &format!("  {}  ", app.id))
            .await
            .expect("trims like the v1 reads");
        assert_eq!(found.id, app.id);
        let missing = project_lookup(&pool, "no-such-project").await;
        assert!(matches!(missing, Err(ApiError::NotFound(_))));
    }

    #[tokio::test]
    async fn list_paginates_through_real_db_keyset() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        // Seeded out of slug order; the SQL keyset must still page a, b, c.
        seed_app(pool, "c", 30020).await;
        seed_app(pool, "a", 30022).await;
        seed_app(pool, "b", 30024).await;
        let access = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        let first = list_projects(
            &harness.state,
            &access,
            PageRequest {
                cursor: None,
                limit: Some(1),
            },
        )
        .await
        .expect("first page");
        assert_eq!(slugs(&first), ["a"]);
        let cursor = first.next_cursor.clone().expect("more remain");
        let second = list_projects(
            &harness.state,
            &access,
            PageRequest {
                cursor: Some(cursor),
                limit: Some(1),
            },
        )
        .await
        .expect("second page");
        assert_eq!(slugs(&second), ["b"]);
        let cursor = second.next_cursor.clone().expect("more remain");
        let third = list_projects(
            &harness.state,
            &access,
            PageRequest {
                cursor: Some(cursor),
                limit: Some(10),
            },
        )
        .await
        .expect("last page");
        assert_eq!(slugs(&third), ["c"]);
        assert_eq!(third.next_cursor, None);
    }

    #[tokio::test]
    async fn list_branches_on_grant_resource() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let one = seed_app(pool, "one", 30030).await;
        seed_app(pool, "two", 30032).await;
        // A project-scoped grant narrows to its single row …
        let scoped = grant_access(
            pool,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: one.id.clone(),
            },
        )
        .await;
        let page = list_projects(&harness.state, &scoped, PageRequest::default())
            .await
            .expect("scoped list");
        assert_eq!(slugs(&page), ["one"]);
        assert_eq!(page.next_cursor, None);
        // … and a cursor past its slug pages to an empty, terminal page.
        let past = list_projects(
            &harness.state,
            &scoped,
            PageRequest {
                cursor: Some("one".into()),
                limit: None,
            },
        )
        .await
        .expect("scoped list past cursor");
        assert!(past.projects.is_empty());
        // A target-scoped grant sees an empty list, never a widening.
        let targeted = grant_access(
            pool,
            &[Scope::ProjectRead],
            Resource::Target {
                project_id: one.id.clone(),
                target_id: "preview".into(),
            },
        )
        .await;
        let page = list_projects(&harness.state, &targeted, PageRequest::default())
            .await
            .expect("target list");
        assert!(page.projects.is_empty());
        assert_eq!(page.next_cursor, None);
        // A grant without the read scope is refused before any row is touched.
        let deploy_only = grant_access(pool, &[Scope::ProjectDeploy], Resource::Instance).await;
        let denied = list_projects(&harness.state, &deploy_only, PageRequest::default()).await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
    }

    #[tokio::test]
    async fn scope_is_verified_before_existence() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let one = seed_app(pool, "alpha", 30040).await;
        let other = seed_app(pool, "beta", 30042).await;
        let scoped = grant_access(
            pool,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: one.id.clone(),
            },
        )
        .await;
        // The sibling project exists, but this grant cannot name it: 403.
        let sibling = get_project(&harness.state, &scoped, &other.id).await;
        assert!(matches!(sibling, Err(ApiError::Forbidden(_))));
        // … and a row that does not exist reads the same 403, never a 404
        // oracle.
        let missing = get_project(&harness.state, &scoped, "no-such-project").await;
        assert!(matches!(missing, Err(ApiError::Forbidden(_))));
        // An instance grant passes scope, so a missing row is a 404.
        let instance = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        let gone = get_project(&harness.state, &instance, "no-such-project").await;
        assert!(matches!(gone, Err(ApiError::NotFound(_))));
        let found = get_project(&harness.state, &instance, &other.id)
            .await
            .expect("instance grant reads");
        assert_eq!(found.slug, "beta");
    }

    #[tokio::test]
    async fn stopped_hides_serving_sha() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let running = seed_app(pool, "live", 30050).await;
        let parked = seed_app(pool, "parked", 30052).await;
        for app in [&running, &parked] {
            db::upsert_deploy(
                pool,
                None,
                &app.id,
                None,
                DeployStatus::Success,
                Some("abc1234"),
                "live\n",
            )
            .await
            .expect("seed success deploy");
        }
        db::patch_app_desired(pool, &parked.id, DesiredState::Stopped)
            .await
            .expect("stop parked");
        let access = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        let live = get_project(&harness.state, &access, &running.id)
            .await
            .expect("running reads");
        assert_eq!(live.serving_sha.as_deref(), Some("abc1234"));
        let stopped = get_project(&harness.state, &access, &parked.id)
            .await
            .expect("stopped reads");
        assert_eq!(stopped.status, "running");
        assert_eq!(stopped.desired_state, "stopped");
        assert_eq!(stopped.serving_sha, None);
    }

    #[tokio::test]
    async fn project_dto_hides_internal_columns() {
        let row = ProjectRow {
            id: "p".into(),
            slug: "s".into(),
            name: "n".into(),
            status: AppStatus::Running.as_str().into(),
            desired_state: DesiredState::Running.as_str().into(),
            serving_sha: Some("abc1234".into()),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let value = serde_json::to_value(project_from_row(&row)).expect("serializes");
        for present in [
            "id",
            "slug",
            "name",
            "status",
            "desiredState",
            "servingSha",
            "createdAt",
            "updatedAt",
        ] {
            assert!(value.get(present).is_some(), "{present} is served");
        }
        for hidden in [
            "fleetBucket",
            "gitPrefix",
            "userId",
            "listenPort",
            "internalPort",
            "lastDeploySha",
            "lastError",
            "deployedConfig",
            "importSource",
            "lastSyncSha",
            "asleepSince",
            "wokeAt",
            "fleetHold",
            "autoDeploy",
        ] {
            assert!(
                value.get(hidden).is_none(),
                "{hidden} must not cross the boundary"
            );
        }
        // A stopped row drops the SHA from the wire entirely.
        let parked = ProjectRow {
            desired_state: DesiredState::Stopped.as_str().into(),
            ..row
        };
        let parked_value = serde_json::to_value(project_from_row(&parked)).expect("serializes");
        assert!(parked_value.get("servingSha").is_none());
        let attempt_value = serde_json::to_value(attempt_from_row(
            "p",
            "production",
            &crate::deployment_target::TargetDeployment {
                id: "d".into(),
                target_id: "t".into(),
                generation: 3,
                sha: "abc1234".into(),
                intent: crate::deployment_target::TargetIntent::Deploy,
                status: crate::deployment_target::TargetDeployStatus::Building,
                error: None,
                created_at: String::new(),
                updated_at: String::new(),
            },
        ))
        .expect("serializes");
        for present in [
            "id",
            "projectId",
            "targetId",
            "sourceRef",
            "generation",
            "sha",
            "intent",
            "status",
            "createdAt",
            "updatedAt",
        ] {
            assert!(attempt_value.get(present).is_some(), "{present} is served");
        }
        assert!(
            attempt_value.get("log").is_none(),
            "the outcome line stays on the /log read"
        );
        assert!(
            attempt_value.get("error").is_none(),
            "a clean attempt carries no error field"
        );
        assert_eq!(
            attempt_value.get("status").and_then(|v| v.as_str()),
            Some("building")
        );
    }

    #[tokio::test]
    async fn deployment_reads_follow_target_rows() {
        use crate::deployment_target::{
            ensure_preview_target, get_deployment, transition, TargetDeployStatus, TargetIntent,
        };
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = seed_app(pool, "scoped", 30060).await;
        let other = seed_app(pool, "other", 30062).await;
        // Queue one production attempt through the trigger path, like an
        // operator would: the status/log arms must read that row back.
        let deployer = deploy_access(pool).await;
        let queued = trigger_deployment(&harness.state, &deployer, &app.id, trigger_body(SHA_A))
            .await
            .expect("trigger");
        let reader = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        let status = deployment_status(&harness.state, &reader, &app.id, &queued.id)
            .await
            .expect("own attempt reads");
        assert_eq!(status.sha, SHA_A);
        assert_eq!(status.status, "queued");
        assert_eq!(status.source_ref, "production");
        assert_eq!(status.project_id, app.id);
        // Still queued: no close reason, so the outcome line is empty.
        let log = deployment_log(&harness.state, &reader, &app.id, &queued.id)
            .await
            .expect("own outcome line reads");
        assert_eq!(log.status, "queued");
        assert!(log.log.is_empty());
        // Fail it through the guarded writer: the /log read carries the
        // attempt's own close reason.
        transition(
            pool,
            &queued.target_id,
            &queued.id,
            queued.generation,
            TargetDeployStatus::Building,
            None,
        )
        .await
        .expect("building");
        transition(
            pool,
            &queued.target_id,
            &queued.id,
            queued.generation,
            TargetDeployStatus::Failed,
            Some("build boom"),
        )
        .await
        .expect("failed");
        let failed = get_deployment(pool, &queued.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(failed.status, TargetDeployStatus::Failed);
        let log = deployment_log(&harness.state, &reader, &app.id, &queued.id)
            .await
            .expect("failed outcome line reads");
        assert_eq!(log.status, "failed");
        assert!(log.log.contains("build boom"), "got {:?}", log.log);
        // Another project's id does not resolve it (ownership binds app_id).
        let cross = deployment_status(&harness.state, &reader, &other.id, &queued.id).await;
        assert!(matches!(cross, Err(ApiError::NotFound(_))));
        // Unknown ids 404.
        let missing = deployment_status(&harness.state, &reader, &app.id, "no-such-deploy").await;
        assert!(matches!(missing, Err(ApiError::NotFound(_))));
        // A preview target's attempt reads under the same project: ownership
        // is the project, never the target kind.
        let preview = ensure_preview_target(pool, &app.id, "refs/heads/feat")
            .await
            .expect("preview target");
        let outcome = crate::deployment_target::advance_desired(
            pool,
            &preview.id,
            SHA_B,
            TargetIntent::Deploy,
        )
        .await
        .expect("advance preview");
        let preview_id = match outcome {
            crate::deployment_target::AdvanceOutcome::Advanced { deployment_id, .. } => {
                deployment_id
            }
            other => panic!("must allocate, got {other:?}"),
        };
        let preview_status = deployment_status(&harness.state, &reader, &app.id, &preview_id)
            .await
            .expect("preview attempt reads");
        assert_eq!(preview_status.source_ref, "refs/heads/feat");
    }

    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn trigger_body(sha: &str) -> TriggerDeploymentBody {
        TriggerDeploymentBody {
            sha: sha.to_string(),
            intent: None,
            idempotency_key: None,
        }
    }

    async fn deploy_access(pool: &sqlx::SqlitePool) -> Access {
        grant_access(pool, &[Scope::ProjectDeploy], Resource::Instance).await
    }

    /// Trigger queues a production attempt; a repeated SHA coalesces onto
    /// it and a repeated idempotency key returns the same row — a retried
    /// request never multiplies a deploy.
    #[tokio::test]
    async fn trigger_queues_coalesces_and_dedups_by_key() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let app = seed_app(pool, "trigger", 30110).await;
        let access = deploy_access(pool).await;
        let first = trigger_deployment(&harness.state, &access, &app.id, trigger_body(SHA_A))
            .await
            .expect("trigger");
        assert_eq!(first.sha, SHA_A);
        assert_eq!(first.status, "queued");
        assert_eq!(first.source_ref, "production");
        // Same SHA while in flight: no new generation, same attempt.
        let second = trigger_deployment(&harness.state, &access, &app.id, trigger_body(SHA_A))
            .await
            .expect("coalesce");
        assert_eq!(second.id, first.id);
        assert_eq!(second.generation, first.generation);
        // New SHA under a key, then the same key again: the same row.
        let keyed = TriggerDeploymentBody {
            sha: SHA_B.to_string(),
            intent: None,
            idempotency_key: Some("key-1".to_string()),
        };
        let third = trigger_deployment(&harness.state, &access, &app.id, keyed.clone())
            .await
            .expect("keyed trigger");
        assert_ne!(third.id, first.id);
        let retried = trigger_deployment(&harness.state, &access, &app.id, keyed)
            .await
            .expect("idempotent retry");
        assert_eq!(retried.id, third.id);
        // Malformed SHAs and intents fail before anything queues.
        assert!(matches!(
            trigger_deployment(&harness.state, &access, &app.id, trigger_body("short")).await,
            Err(ApiError::BadRequest(_))
        ));
        assert!(matches!(
            trigger_deployment(
                &harness.state,
                &access,
                &app.id,
                TriggerDeploymentBody {
                    sha: SHA_A.to_string(),
                    intent: Some("rollback".to_string()),
                    idempotency_key: None,
                },
            )
            .await,
            Err(ApiError::BadRequest(_))
        ));
        // A read-only grant cannot trigger.
        let reader = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        assert!(matches!(
            trigger_deployment(&harness.state, &reader, &app.id, trigger_body(SHA_A)).await,
            Err(ApiError::Forbidden(_))
        ));
        // Unknown projects 404 (after the scope check, like the reads).
        assert!(matches!(
            trigger_deployment(
                &harness.state,
                &access,
                "no-such-project",
                trigger_body(SHA_A)
            )
            .await,
            Err(ApiError::NotFound(_))
        ));
    }

    /// Rollback pins the serving tip, then queues the restore: the pin
    /// survives reconciliation, so the rejected tip is never redeployed
    /// while the rollback runs.
    #[tokio::test]
    async fn rollback_pins_the_rejected_tip() {
        use crate::deployment_target::{
            advance_desired, ensure_production_target, get_target, transition, try_activate,
            AdvanceOutcome, TargetDeployStatus, TargetIntent,
        };
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        crate::deployment_target::store::apply_schema(pool)
            .await
            .expect("targets schema");
        let app = seed_app(pool, "rollback", 30112).await;
        let access = deploy_access(pool).await;
        // Serve SHA_A through the guarded writers first.
        let target = ensure_production_target(pool, &app.id)
            .await
            .expect("target");
        let (generation, deployment_id) =
            match advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                .await
                .expect("advance")
            {
                AdvanceOutcome::Advanced {
                    generation,
                    deployment_id,
                } => (generation, deployment_id),
                other => panic!("must allocate, got {other:?}"),
            };
        for next in [
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
            TargetDeployStatus::Migrating,
            TargetDeployStatus::Activating,
        ] {
            transition(pool, &target.id, &deployment_id, generation, next, None)
                .await
                .expect("step");
        }
        assert!(try_activate(pool, &target.id, &deployment_id, generation)
            .await
            .expect("activate")
            .is_applied());
        // Roll back to SHA_B: the serving tip pins, the restore queues.
        let rolled = rollback_target(
            &harness.state,
            &access,
            &app.id,
            TriggerRollbackBody {
                sha: SHA_B.to_string(),
            },
        )
        .await
        .expect("rollback");
        assert_eq!(rolled.sha, SHA_B);
        assert_eq!(rolled.intent, "rollback");
        let pinned = get_target(pool, &target.id)
            .await
            .expect("read")
            .expect("row");
        assert_eq!(pinned.pinned_sha.as_deref(), Some(SHA_A));
        // Reconciliation must not redeploy the pinned tip now.
        assert!(matches!(
            trigger_deployment(&harness.state, &access, &app.id, trigger_body(SHA_A)).await,
            Err(ApiError::Conflict(_))
        ));
        // Rolling back to the serving SHA itself is a no-op conflict.
        assert!(matches!(
            rollback_target(
                &harness.state,
                &access,
                &app.id,
                TriggerRollbackBody {
                    sha: SHA_A.to_string()
                },
            )
            .await,
            Err(ApiError::Conflict(_))
        ));
    }

    /// Sync status reports the loop's observation plus the committed
    /// production pointers; unobserved projects report empty, never 404.
    #[tokio::test]
    async fn sync_status_reports_observation_and_pointers() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        crate::deployment_target::store::apply_schema(pool)
            .await
            .expect("targets schema");
        // `project_sync_status` also reads the reconciler's observation row
        // and the delivery pending set: same idempotent ensures boot runs.
        crate::host::reconcile::ensure_schema(pool)
            .await
            .expect("reconcile schema");
        crate::api::github_webhook::ensure_schema(pool)
            .await
            .expect("delivery schema");
        let app = seed_app(pool, "syncstat", 30114).await;
        let reader = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        let status = project_sync_status(&harness.state, &reader, &app.id)
            .await
            .expect("status");
        assert_eq!(status.project_id, app.id);
        assert_eq!(status.last_observed_at, None);
        assert_eq!(status.pending_deliveries, 0);
        assert_eq!(status.serving_sha, None);
        assert_eq!(status.current_generation, 0);
        // After a trigger the pointers move with the target.
        let deployer = deploy_access(pool).await;
        trigger_deployment(&harness.state, &deployer, &app.id, trigger_body(SHA_A))
            .await
            .expect("trigger");
        let moved = project_sync_status(&harness.state, &reader, &app.id)
            .await
            .expect("status again");
        assert_eq!(moved.desired_sha.as_deref(), Some(SHA_A));
        assert_eq!(moved.current_generation, 1);
    }
}
