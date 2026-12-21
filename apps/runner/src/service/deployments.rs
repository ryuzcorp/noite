//! Project deployment orchestration: attempts, triggers, rollbacks, history.
//!
//! The implementation behind the `/api/v1/projects/{id}/deployments/*`,
//! `.../targets` and `.../rollback` reads and mutations (plus the deployment
//! history the ops surface serves): auth + scope checks run first, every
//! fallible store or host step maps to [`ApiError`], and handlers only
//! decode, call one function here, and encode.

use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::{Access, Resource, Scope};
use crate::deployment_target::{PinReason, TargetDeployStatus, TargetKind};
use crate::AppState;

/// One deployment's outcome line. Finished deployments never change, so
/// callers may cache this by deployment id. The text is the linked run's own
/// stored build log: the v1 row's own log for a v1-served id, the attempt's
/// own linked row for an attempt id (a queued attempt reads empty, a failed
/// or cancelled one carries its close reason, appended to its own log where
/// one exists). An attempt never borrows another target's or another run's
/// log.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentLog {
    /// Owning project id.
    pub project_id: String,
    /// Deployment row id: the attempt id, or the v1 deploy id served.
    pub deployment_id: String,
    /// Persisted lifecycle at read time (same vocabulary as the served
    /// deployment's status).
    pub status: String,
    /// The stored build log for a successful deployment, the close reason
    /// as an `ERROR:` line for a failed one, or empty while in flight.
    pub log: String,
}

/// One deployment served through the attempt shape: the immutable
/// `target_deployment` row `(target, generation, sha, intent)` the pipeline
/// drives to activation, or the v1 production `deploy` row that same
/// pipeline wrote beside it (served with its own id and `DeployStatus`
/// vocabulary). `desired_sha` (what the target wants) and the serving pointer
/// move only through guarded writers.

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TargetAttempt {
    /// Deployment id: the attempt id, or the v1 deploy id when this serves
    /// a v1 row.
    pub id: String,
    /// Owning project id (`app.id`).
    pub project_id: String,
    /// Owning target row id. `None` when a v1 row has no production target
    /// at all (no attempt ever drove it and none was ever fenced): the id
    /// would name no real target, so the field is absent on the wire.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    /// Target ref: `production`, or `refs/heads/<branch>` for a preview.
    pub source_ref: String,
    /// The target's generation this attempt runs under; a stale
    /// completion (behind `current_generation`) is refused, never routed.
    pub generation: i64,
    /// Commit SHA this attempt drives.
    pub sha: String,
    /// Why the deployment exists (`deploy` | `rollback` | `resume` for an
    /// attempt; `deploy` | `rollback` | `redeploy` | `branch` for a v1 row).
    pub intent: String,
    /// Persisted lifecycle: the target vocabulary (`queued`, `building`,
    /// `checking`, `staging`, `migrating`, `activating`, `serving`,
    /// `superseded`, `failed`, `cancelled`, `stopped`) for an attempt, the
    /// deploy vocabulary (`queued`, `building`, `deploying`, `success`,
    /// `failed`, `cancelled`, `stalled`) when serving a v1 row.
    pub status: String,
    /// One-line close reason of a terminal attempt; `None` while in flight
    /// and on success.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Row creation time (ISO-8601 UTC).
    pub created_at: String,
    /// Last row update (ISO-8601 UTC).
    pub updated_at: String,
    /// First line of the deployment's commit message, when the git store
    /// knows the commit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_message: Option<String>,
    /// Commit author name, when the git store knows the commit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_author: Option<String>,
    /// Display name of the principal/CI that triggered the attempt, when
    /// recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// Run-start time (absent while the attempt is still queued, or when it
    /// was superseded before the run started): the linked v1 deploy row's
    /// creation time — the pipeline records the row it creates or continues
    /// when the run starts. A v1-served deployment reports its own row's
    /// creation time once past queued.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    /// Close time of a terminal attempt (absent while in flight).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    /// Queue-to-close duration in milliseconds (absent while in flight):
    /// `finished_at` minus `started_at` when the run started, else minus
    /// `created_at`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    /// Workload identity the served generation publishes: the Cello
    /// account issuer, federated issuer and worker subject recorded when
    /// the deploy carrying OIDC bindings succeeded (the dashboard trust
    /// snippets and the authority's workload-token exchange read it
    /// back). Absent for non-OIDC deploys — and for attempt rows, which
    /// never join the v1 row that carries it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workload_identity: Option<WorkloadIdentity>,
}

/// Build the served identity from a v1 row's stamped columns: the subject
/// plus at least one issuer means the successful deploy recorded one;
/// anything else (older rows, non-OIDC deploys) serves none. Cello reports
/// each issuer as `null` when its binding is absent, so single-binding
/// deploys serve a partial identity — never a constructed one.
fn workload_identity_of(
    issuer: Option<String>,
    federated_issuer: Option<String>,
    subject: Option<String>,
) -> Option<WorkloadIdentity> {
    let subject = subject?;
    if issuer.is_none() && federated_issuer.is_none() {
        return None;
    }
    Some(WorkloadIdentity {
        issuer,
        federated_issuer,
        subject,
    })
}

/// Workload identity of one OIDC deployment: the Cello account issuer the
/// fleet publishes, the federated issuer, and the worker subject it mints
/// tokens for. Either issuer is absent when the deployment declares only
/// the other binding (Cello reports `null`); the subject is always
/// present.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkloadIdentity {
    /// The account issuer (`<origin>/_cello/oidc/accounts/<id>`).
    pub issuer: Option<String>,
    /// The federated issuer (`<issuer>/federated`).
    pub federated_issuer: Option<String>,
    /// The worker subject Cello mints (`worker:<id>`).
    pub subject: String,
}

/// `POST /api/v1/projects/{id}/deployments` body: which commit to drive on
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

/// `POST /api/v1/projects/{id}/rollback` body: the SHA to restore. The
/// currently serving SHA is pinned as the rejected tip first, so
/// reconciliation cannot redeploy it while the rollback runs.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TriggerRollbackBody {
    /// Full 40-char lowercase hex commit SHA to serve again.
    pub sha: String,
}

/// `GET /api/v1/projects/{id}/sync-status`: the GitHub observe loop's own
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

/// MCP/HTTP shared read: one deployment's persisted status. An attempt id
/// reads the attempt itself; a v1 production deploy id serves the v1 row
/// (its own id and `DeployStatus` vocabulary), so a client polling the id
/// the push pipeline handed back keeps reading `success`. The row is pinned
/// to the project either way: an unknown id and a deployment owned by
/// another project both read as not found.
pub async fn deployment_status(
    state: &AppState,
    access: &Access,
    project: &str,
    deployment: &str,
) -> Result<TargetAttempt, ApiError> {
    let app = super::projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        super::projects::require_project_read,
    )
    .await?;
    let mut attempt = match resolve_deployment(&state.pool, &app.id, deployment).await? {
        ResolvedDeployment::Attempt(attempt) => attempt,
        ResolvedDeployment::V1(row) => attempt_from_v1(&state.pool, &app.id, &row).await?,
    };
    // An attempt row carries no identity itself: join the v1 row it drove
    // (when one exists) so the detail serves what the generation publishes.
    if attempt.workload_identity.is_none() {
        if let Some(row) = correlated_row_for_attempt(&state.pool, &app.id, &attempt).await? {
            attempt.workload_identity = workload_identity_of(
                row.workload_issuer,
                row.workload_federated_issuer,
                row.workload_subject,
            );
        }
    }
    let mut attempts = [attempt];
    enrich_attempts(state, &app, access, &mut attempts).await?;
    attempt = attempts.into_iter().next().expect("single attempt");
    Ok(attempt)
}

/// MCP/HTTP shared read: one deployment's outcome line — the linked run's
/// own stored build log. A queued attempt reads empty; a failed or cancelled
/// attempt carries its close reason (appended to its own log where one
/// exists); any other past-queued attempt serves its own linked row's log.
pub async fn deployment_log(
    state: &AppState,
    access: &Access,
    project: &str,
    deployment: &str,
) -> Result<DeploymentLog, ApiError> {
    let app = super::projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        super::projects::require_project_read,
    )
    .await?;
    match resolve_deployment(&state.pool, &app.id, deployment).await? {
        ResolvedDeployment::Attempt(attempt) => {
            let stored = correlated_row_for_attempt(&state.pool, &app.id, &attempt).await?;
            let status = attempt.status.as_str();
            let reason = attempt
                .error
                .clone()
                .map(|error| format!("ERROR: {error}\n"))
                .unwrap_or_default();
            // Queued attempts have no run yet, so they read empty even when
            // an older run of the same SHA left a stored log behind. A
            // failed or cancelled attempt serves its linked row unchanged
            // once that row is closed: `Progress::fail` already wrote the
            // `ERROR:` line, so appending the close reason would show it
            // twice. The reason is appended only when the linked row isn't
            // closed yet (a stale link) or when there is no row at all.
            // Past-queued attempts otherwise serve their own linked row.
            let log = if status == TargetDeployStatus::Queued.as_str() {
                String::new()
            } else if status == TargetDeployStatus::Failed.as_str()
                || status == TargetDeployStatus::Cancelled.as_str()
            {
                match stored {
                    Some(row) if row.status.is_terminal() => row.log,
                    Some(row) if !row.log.is_empty() => format!("{}{reason}", row.log),
                    _ => reason,
                }
            } else {
                match stored {
                    Some(row) if !row.log.is_empty() => row.log,
                    _ => reason,
                }
            };
            Ok(DeploymentLog {
                project_id: attempt.project_id.clone(),
                deployment_id: attempt.id.clone(),
                status: attempt.status.clone(),
                log,
            })
        }
        ResolvedDeployment::V1(row) => {
            let status = row.status.as_str().to_string();
            Ok(DeploymentLog {
                project_id: app.id.clone(),
                deployment_id: row.id.clone(),
                status,
                log: row.log.clone(),
            })
        }
    }
}

/// The exact v1 row one attempt drives: the row the pipeline linked to the
/// attempt when the run started. A production attempt matches only a
/// production row; a preview attempt only the row of its own environment —
/// never another target's or another run's text. `None` while the run has
/// not started (or on rows that predate the link). The whole row is
/// returned (not just its log) so the read can tell a closed row — whose
/// own text already carries the outcome — from a stale open link.
async fn correlated_row_for_attempt(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    attempt: &TargetAttempt,
) -> Result<Option<crate::models::Deploy>, ApiError> {
    let link: Option<(Option<String>,)> =
        sqlx::query_as("SELECT deploy_id FROM target_deployment WHERE id = ?")
            .bind(&attempt.id)
            .fetch_optional(pool)
            .await
            .map_err(internal)?;
    let Some((Some(deploy_id),)) = link else {
        return Ok(None);
    };
    let Some(row) = crate::db::get_deploy(pool, project_id, &deploy_id)
        .await
        .map_err(internal)?
    else {
        return Ok(None);
    };
    if attempt.source_ref == "production" {
        if row.environment_id.is_some() {
            return Ok(None);
        }
    } else {
        let matched = crate::db::get_environment_by_ref(pool, project_id, &attempt.source_ref)
            .await
            .map_err(internal)?
            .is_some_and(|env| row.environment_id.as_deref() == Some(env.id.as_str()));
        if !matched {
            return Ok(None);
        }
    }
    Ok(Some(row))
}

/// What a `{deployment_id}` named: a target attempt, or a v1 production
/// deploy row served through the same shape.
enum ResolvedDeployment {
    Attempt(TargetAttempt),
    V1(crate::models::Deploy),
}

/// Resolve one deployment id within a project, after the scope and project
/// lookups above. Attempt ids win: a trigger's id always reads the attempt
/// it named. Otherwise a v1 production deploy row of this app serves (its
/// own id, status and log); preview rows never widen into this surface, and
/// a missing row — or a row owned by another project — reads as not found,
/// never as an oracle.
async fn resolve_deployment(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    deployment: &str,
) -> Result<ResolvedDeployment, ApiError> {
    if let Some(row) = crate::deployment_target::get_deployment(pool, deployment.trim())
        .await
        .map_err(internal)?
    {
        let target = crate::deployment_target::get_target(pool, &row.target_id)
            .await
            .map_err(internal)?
            .ok_or_else(|| ApiError::not_found("deployment not found"))?;
        if target.app_id != project_id {
            return Err(ApiError::not_found("deployment not found"));
        }
        return Ok(ResolvedDeployment::Attempt(attempt_from_row(
            project_id,
            &target.source_ref,
            &row,
        )));
    }
    let Some(row) = crate::db::get_deploy(pool, project_id, deployment.trim())
        .await
        .map_err(internal)?
    else {
        return Err(ApiError::not_found("deployment not found"));
    };
    if row.environment_id.is_some() {
        return Err(ApiError::not_found("deployment not found"));
    }
    Ok(ResolvedDeployment::V1(row))
}

/// Serve one v1 production deploy row through the attempt shape: its own
/// id, SHA, intent, status, error and timestamps, on the coordinates of the
/// attempt that drove it — the pipeline links each run's row to its attempt
/// when the run starts, so the row reports the fence that actually drove it
/// instead of borrowing a later same-SHA attempt's. A row no attempt drove
/// yet reports the production target at generation zero; a row with no
/// production target at all reports no target id rather than a fabricated
/// one. A row with no recorded SHA yet still serves its own status, with an
/// empty SHA.
async fn attempt_from_v1(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    row: &crate::models::Deploy,
) -> Result<TargetAttempt, ApiError> {
    let sha = row.sha.clone().unwrap_or_default();
    let (target_id, generation) = match driving_attempt(pool, &row.id).await? {
        Some((target_id, generation)) => (Some(target_id), generation),
        None => match production_target_id(pool, project_id).await? {
            Some(target_id) => (Some(target_id), 0),
            None => (None, 0),
        },
    };
    let workload_identity = workload_identity_of(
        row.workload_issuer.clone(),
        row.workload_federated_issuer.clone(),
        row.workload_subject.clone(),
    );
    // A v1 row is created when its run is queued, so its own creation time
    // is the run start only once the run actually started.
    let started_at = if row.status == crate::models::DeployStatus::Queued {
        None
    } else {
        Some(row.created_at.clone())
    };
    Ok(TargetAttempt {
        id: row.id.clone(),
        project_id: project_id.to_string(),
        target_id,
        source_ref: "production".to_string(),
        generation,
        sha,
        intent: row.intent.as_str().to_string(),
        status: row.status.as_str().to_string(),
        error: row.error.clone(),
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
        commit_message: None,
        commit_author: None,
        actor: None,
        started_at,
        finished_at: None,
        duration_ms: None,
        workload_identity,
    })
}

/// The production target row id of a project, if one was ever fenced.
async fn production_target_id(
    pool: &sqlx::SqlitePool,
    project_id: &str,
) -> Result<Option<String>, ApiError> {
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM deployment_target WHERE app_id = ? AND source_ref = 'production'",
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    Ok(row.map(|(id,)| id))
}

/// The attempt that drove one v1 row: `(target_id, generation)` of the row
/// linked to this deploy id when its run started. `None` while no run has
/// linked it — the row then reports no attempt's coordinates.
async fn driving_attempt(
    pool: &sqlx::SqlitePool,
    deploy_id: &str,
) -> Result<Option<(String, i64)>, ApiError> {
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT target_id, generation FROM target_deployment WHERE deploy_id = ? \
         ORDER BY generation DESC, rowid DESC LIMIT 1",
    )
    .bind(deploy_id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    Ok(row)
}

/// DDL for the deploy idempotency keys (`POST /api/v1/projects/{id}/deployments`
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

pub(crate) fn require_project_deploy(access: &Access, project_id: &str) -> Result<(), ApiError> {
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

pub(crate) fn attempt_from_row(
    project_id: &str,
    source_ref: &str,
    row: &crate::deployment_target::TargetDeployment,
) -> TargetAttempt {
    TargetAttempt {
        id: row.id.clone(),
        project_id: project_id.to_string(),
        target_id: Some(row.target_id.clone()),
        source_ref: source_ref.to_string(),
        generation: row.generation,
        sha: row.sha.clone(),
        intent: row.intent.as_str().to_string(),
        status: row.status.as_str().to_string(),
        error: row.error.clone(),
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
        commit_message: None,
        commit_author: None,
        actor: None,
        started_at: None,
        finished_at: None,
        duration_ms: None,
        workload_identity: None,
    }
}

/// Best-effort mutation audit: a failure to append never fails the trigger
/// itself (the guarded writers already committed), it only logs.
pub(crate) async fn audit_mutation(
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
    let app = super::projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_deploy,
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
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
                let mut attempt = attempt_from_row(&app.id, "production", &row);
                let mut attempts = [attempt];
                enrich_attempts(state, &app, access, &mut attempts).await?;
                attempt = attempts.into_iter().next().expect("single attempt");
                return Ok(attempt);
            }
        }
    }
    let target = ensure_production_target(&state.pool, &app.id)
        .await
        .map_err(internal)?;
    let outcome = advance_desired(&state.pool, &target.id, &sha, intent)
        .await
        .map_err(internal)?;
    let (row, outcome_word) = match outcome {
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
                pinned_sha
                    .map(|s| format!(" (pinned: {s})"))
                    .unwrap_or_default(),
            )));
        }
        // Unreachable through the superseding entry point (only the
        // upload path refuses in-flight); a conflict is the truthful
        // shape if it ever fires.
        AdvanceOutcome::RefusedInFlight { .. } => {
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
            return Err(ApiError::conflict(
                "another deployment is already driving this target; wait for it to settle",
            ));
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
    if outcome_word == "ok" {
        if let Err(e) = crate::deployment_target::store::record_deployment_actor(
            &state.pool,
            &row.id,
            &access.principal_id,
        )
        .await
        {
            tracing::warn!(error = %e, "deployment actor record failed");
        }
    }
    let mut attempt = attempt_from_row(&app.id, "production", &row);
    let mut attempts = [attempt];
    enrich_attempts(state, &app, access, &mut attempts).await?;
    attempt = attempts.into_iter().next().expect("single attempt");
    Ok(attempt)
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
    let app = super::projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_deploy,
    )
    .await?;
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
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
    let (row, outcome_word) = match outcome {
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
                pinned_sha
                    .map(|s| format!(" (pinned: {s})"))
                    .unwrap_or_default(),
            )));
        }
        // Unreachable through the superseding entry point (only the
        // upload path refuses in-flight); a conflict is the truthful
        // shape if it ever fires.
        AdvanceOutcome::RefusedInFlight { .. } => {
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
            return Err(ApiError::conflict(
                "another deployment is already driving this target; wait for it to settle",
            ));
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
    if outcome_word == "ok" {
        if let Err(e) = crate::deployment_target::store::record_deployment_actor(
            &state.pool,
            &row.id,
            &access.principal_id,
        )
        .await
        {
            tracing::warn!(error = %e, "deployment actor record failed");
        }
    }
    let mut attempt = attempt_from_row(&app.id, "production", &row);
    let mut attempts = [attempt];
    enrich_attempts(state, &app, access, &mut attempts).await?;
    attempt = attempts.into_iter().next().expect("single attempt");
    Ok(attempt)
}

/// MCP/HTTP shared read: the observe loop's status for one project plus
/// the production target's committed pointers. Needs `project:read`.
pub async fn project_sync_status(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<ProjectSyncStatus, ApiError> {
    let app = super::projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        super::projects::require_project_read,
    )
    .await?;
    let status = crate::fleet::reconcile::sync_status(&state.pool, &app.id)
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

/// Truncate to at most `max` bytes on a UTF-8 character boundary: commit
/// subjects/authors are pusher-controlled and stay bounded in every read.
pub(crate) fn truncate_utf8(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_string();
    }
    let mut end = max;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

/// Commit metadata from the project's git mirror via the forge reads: the
/// commit subject (first line) and author name, capped for transport, or
/// `None` when the SHA is malformed or the mirror/commit is unavailable.
pub(crate) async fn commit_meta_in(
    mirror: &std::path::Path,
    sha: &str,
) -> Option<(String, String)> {
    let sha = sha.trim();
    if sha.len() != 40 || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let log = crate::git::forge::log_at(mirror, sha, None, 0, Some(1))
        .await
        .ok()?;
    let commit = log.commits.into_iter().next()?;
    Some((
        truncate_utf8(&commit.subject, 256),
        truncate_utf8(&commit.author_name, 128),
    ))
}

/// A safe display name for an actor: emails lose their domain so no
/// operator address rides the deployment shape.
pub(crate) fn actor_display(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let name = raw.split_once('@').map_or(raw, |(local, _)| local.trim());
    (!name.is_empty()).then(|| name.to_string())
}

/// The account display name that triggered this exact attempt, recorded at
/// creation, with the linked v1 deploy actor as the legacy fallback. Never
/// reads a newest-per-SHA audit row (that misattributes coalesced retries).
async fn actor_for_attempt(pool: &sqlx::SqlitePool, deployment_id: &str) -> Option<String> {
    let recorded: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT da.principal_id, p.display FROM deployment_actor da \
         LEFT JOIN principal p ON p.id = da.principal_id WHERE da.deployment_id = ? LIMIT 1",
    )
    .bind(deployment_id)
    .fetch_optional(pool)
    .await
    .ok()?;
    if let Some((principal_id, display)) = recorded {
        return actor_display(display.as_deref().unwrap_or(&principal_id));
    }
    let direct: Option<Option<String>> =
        sqlx::query_scalar("SELECT actor FROM deploy WHERE id = ? LIMIT 1")
            .bind(deployment_id)
            .fetch_optional(pool)
            .await
            .ok()?;
    if let Some(Some(actor)) = direct {
        if let Some(name) = actor_display(&actor) {
            return Some(name);
        }
    }
    let linked: Option<Option<String>> = sqlx::query_scalar(
        "SELECT d.actor FROM target_deployment td \
         JOIN deploy d ON d.id = td.deploy_id WHERE td.id = ? LIMIT 1",
    )
    .bind(deployment_id)
    .fetch_optional(pool)
    .await
    .ok()?;
    linked.flatten().and_then(|actor| actor_display(&actor))
}

/// Whether an attempt's status string is terminal (target or v1 vocabulary).
pub(crate) fn attempt_status_is_terminal(status: &str) -> bool {
    matches!(
        status,
        "serving" | "superseded" | "failed" | "cancelled" | "stopped" | "success" | "stalled"
    )
}

/// Milliseconds between two RFC 3339 timestamps: `None` when either end is
/// missing or unparseable, or the finish predates the start.
pub(crate) fn duration_ms_between(start: &str, end: &str) -> Option<i64> {
    let start = chrono::DateTime::parse_from_rfc3339(start)
        .ok()?
        .timestamp_millis();
    let end = chrono::DateTime::parse_from_rfc3339(end)
        .ok()?
        .timestamp_millis();
    end.checked_sub(start).filter(|delta| *delta >= 0)
}

/// One batched lookup of run-start times for attempts that do not carry one
/// yet (the get/trigger/rollback paths, which build the attempt without the
/// list query's join): the linked v1 row's creation time per attempt id.
/// Attempts with no linked row yet (still queued, or superseded before the
/// run started) keep no `startedAt`.
async fn backfill_started_at(
    pool: &sqlx::SqlitePool,
    attempts: &mut [TargetAttempt],
) -> Result<(), ApiError> {
    let missing: Vec<&str> = attempts
        .iter()
        .filter(|attempt| attempt.started_at.is_none())
        .map(|attempt| attempt.id.as_str())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut builder = sqlx::QueryBuilder::new(
        "SELECT td.id, d.created_at FROM target_deployment td \
         JOIN deploy d ON d.id = td.deploy_id WHERE td.id IN (",
    );
    let mut ids = builder.separated(", ");
    for id in &missing {
        ids.push_bind(*id);
    }
    ids.push_unseparated(") ");
    let rows: Vec<(String, String)> = builder
        .build_query_as()
        .fetch_all(pool)
        .await
        .map_err(internal)?;
    let starts: std::collections::HashMap<&str, &str> = rows
        .iter()
        .map(|(id, created_at)| (id.as_str(), created_at.as_str()))
        .collect();
    for attempt in attempts.iter_mut() {
        if attempt.started_at.is_none() {
            if let Some(start) = starts.get(attempt.id.as_str()) {
                attempt.started_at = Some(start.to_string());
            }
        }
    }
    Ok(())
}

/// Fill deployment metadata (commit subject/author, actor, startedAt,
/// finishedAt, durationMs) on a set of attempts, reading the project mirror
/// at most once and each SHA at most once. `startedAt` is the linked v1
/// row's creation time (the run start); rows the list query already joined
/// carry it, the rest are backfilled here in one batched lookup.
pub(crate) async fn enrich_attempts(
    state: &crate::AppState,
    app: &crate::models::App,
    access: &Access,
    attempts: &mut [TargetAttempt],
) -> Result<(), ApiError> {
    if attempts.is_empty() {
        return Ok(());
    }
    backfill_started_at(&state.pool, attempts).await?;
    let mut mirror: Option<Option<std::path::PathBuf>> = None;
    let mut cache: std::collections::HashMap<String, Option<(String, String)>> =
        std::collections::HashMap::new();
    for attempt in attempts.iter_mut() {
        let sha = attempt.sha.trim().to_string();
        if !sha.is_empty() {
            if !cache.contains_key(&sha) {
                if mirror.is_none() {
                    mirror = Some(crate::git::forge::read_mirror(state, &app.slug).await.ok());
                }
                let meta = match mirror.as_ref().and_then(|m| m.as_deref()) {
                    Some(path) => commit_meta_in(path, &sha).await,
                    None => None,
                };
                cache.insert(sha.clone(), meta);
            }
            if let Some((message, author)) = cache.get(&sha).cloned().flatten() {
                attempt.commit_message = Some(message);
                attempt.commit_author = Some(author);
            }
        }
        if attempt.finished_at.is_none() && attempt_status_is_terminal(&attempt.status) {
            attempt.finished_at = Some(attempt.updated_at.clone());
        }
        if attempt.duration_ms.is_none() {
            if let Some(finished) = attempt.finished_at.clone() {
                let start = attempt
                    .started_at
                    .clone()
                    .unwrap_or_else(|| attempt.created_at.clone());
                attempt.duration_ms = duration_ms_between(&start, &finished);
            }
        }
        if attempt.actor.is_none() && matches!(access.resource, Resource::Instance) {
            attempt.actor = actor_for_attempt(&state.pool, &attempt.id).await;
        }
    }
    Ok(())
}

/// Default page size for `GET .../deployments`.
const DEFAULT_LIMIT: u16 = 50;

/// Hard cap: one page never carries more than this many attempts.
const MAX_LIMIT: u16 = 100;

/// Keyset page over one project's deployment attempts, newest first.
/// `next_cursor` carries the next page's `cursor`, `None` on the last page.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentPage {
    pub deployments: Vec<TargetAttempt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Query shape of `GET .../deployments`: keyset cursor plus the filters
/// the dashboard needs (`status` is one persisted lifecycle name,
/// `targetId` one target row id).
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentListQuery {
    pub cursor: Option<String>,
    pub limit: Option<u16>,
    pub status: Option<String>,
    pub target_id: Option<String>,
}

impl DeploymentListQuery {
    fn effective_limit(&self) -> i64 {
        self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as i64
    }
}

/// One routable target as the API serves it: the committed pointers
/// plus the newest attempt's outcome, so the dashboard can render
/// production + preview branches with status in one fetch.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TargetSummary {
    /// Target row id.
    pub id: String,
    /// Owning project id.
    pub project_id: String,
    /// `production` or `preview`.
    pub kind: String,
    /// `production`, or `refs/heads/<branch>` for a preview.
    pub source_ref: String,
    /// What the target wants; `None` before the first deploy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired_sha: Option<String>,
    /// What serves traffic; `None` when never routed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serving_sha: Option<String>,
    /// The attempt that produced `serving_sha`, when any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serving_deployment_id: Option<String>,
    /// Monotonic generation fencing stale completions.
    pub current_generation: i64,
    /// Operator stop/rollback pin, when recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_reason: Option<String>,
    /// Newest attempt's lifecycle, when the target has attempts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    /// Newest attempt's row id, when the target has attempts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_deployment_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

pub(crate) fn require_project_read(access: &Access, project_id: &str) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectRead, Some(project_id), None) {
        Ok(())
    } else {
        Err(ApiError::forbidden("grant does not allow this operation"))
    }
}

fn internal(e: sqlx::Error) -> ApiError {
    tracing::warn!(error = %format!("{e:#}"), "ops datastore read failed");
    ApiError::internal("runner could not read the resource")
}

/// One deployment attempt row plus its target's ref, newest first. Status
/// and intent ride as plain strings: the list serves history, it never
/// branches on lifecycle.
#[derive(Debug, Clone, sqlx::FromRow)]
struct DeploymentHistoryRow {
    id: String,
    target_id: String,
    generation: i64,
    sha: String,
    intent: String,
    status: String,
    error: Option<String>,
    created_at: String,
    updated_at: String,
    /// The linked v1 row's creation time (the run start), if the run started.
    started: Option<String>,
    source_ref: String,
    workload_issuer: Option<String>,
    workload_federated_issuer: Option<String>,
    workload_subject: Option<String>,
}

impl DeploymentHistoryRow {
    fn attempt(&self, project_id: &str) -> TargetAttempt {
        TargetAttempt {
            id: self.id.clone(),
            project_id: project_id.to_string(),
            target_id: Some(self.target_id.clone()),
            source_ref: self.source_ref.clone(),
            generation: self.generation,
            sha: self.sha.clone(),
            intent: self.intent.clone(),
            status: self.status.clone(),
            error: self.error.clone(),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
            commit_message: None,
            commit_author: None,
            actor: None,
            started_at: self.started.clone(),
            finished_at: None,
            duration_ms: None,
            workload_identity: workload_identity_of(
                self.workload_issuer.clone(),
                self.workload_federated_issuer.clone(),
                self.workload_subject.clone(),
            ),
        }
    }
}

/// Cursor wire format `"<created_at>|<id>"`: timestamps sort newest-first,
/// the id breaks ties within one timestamp tick.
fn encode_cursor(row: &DeploymentHistoryRow) -> String {
    format!("{}|{}", row.created_at, row.id)
}

fn decode_cursor(cursor: &str) -> Result<(String, String), ApiError> {
    match cursor.split_once('|') {
        Some((ts, id)) if !ts.is_empty() && !id.is_empty() => Ok((ts.to_string(), id.to_string())),
        _ => Err(ApiError::bad("invalid cursor")),
    }
}

fn valid_status(status: &str) -> bool {
    matches!(
        status,
        "queued"
            | "building"
            | "checking"
            | "staging"
            | "migrating"
            | "activating"
            | "serving"
            | "superseded"
            | "failed"
            | "cancelled"
            | "stopped"
    )
}

/// MCP/HTTP shared read: one project's deployment attempts, newest first,
/// keyset-paginated with optional status/target filters. Previews read here
/// too — ownership is the project, never the target kind. A missing row
/// and an attempt owned by another project both read as empty pages, so
/// one project can never observe another's attempts.
pub async fn list_deployments(
    state: &AppState,
    access: &Access,
    project: &str,
    query: DeploymentListQuery,
) -> Result<DeploymentPage, ApiError> {
    let app =
        super::projects::resolve_scoped_project(&state.pool, access, project, require_project_read)
            .await?;
    let project = app.id.as_str();
    if let Some(status) = &query.status {
        if !valid_status(status) {
            return Err(ApiError::bad("status must be a deployment lifecycle name"));
        }
    }
    let limit = query.effective_limit();
    let (cursor_ts, cursor_id) = match &query.cursor {
        Some(cursor) if !cursor.is_empty() => {
            let (ts, id) = decode_cursor(cursor)?;
            (Some(ts), Some(id))
        }
        _ => (None, None),
    };
    // Keyset over (created_at, id): a cursor naming a vanished attempt
    // still positions lexicographically.
    let rows: Vec<DeploymentHistoryRow> = sqlx::query_as(
        "SELECT d.id, d.target_id, d.generation, d.sha, d.intent, d.status, \
         d.error, d.created_at, d.updated_at, v.created_at AS started, t.source_ref, \
         v.workload_issuer, v.workload_federated_issuer, v.workload_subject \
         FROM target_deployment d JOIN deployment_target t ON t.id = d.target_id \
         LEFT JOIN deploy v ON v.id = d.deploy_id \
         WHERE t.app_id = ? \
         AND (? IS NULL OR t.id = ?) \
         AND (? IS NULL OR d.status = ?) \
         AND (? IS NULL OR d.created_at < ? OR (d.created_at = ? AND d.id < ?)) \
         ORDER BY d.created_at DESC, d.id DESC LIMIT ?",
    )
    .bind(project)
    .bind(query.target_id.as_deref())
    .bind(query.target_id.as_deref())
    .bind(query.status.as_deref())
    .bind(query.status.as_deref())
    .bind(cursor_ts.as_deref())
    .bind(cursor_ts.as_deref())
    .bind(cursor_ts.as_deref())
    .bind(cursor_id.as_deref())
    .bind(limit + 1)
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;
    let next_cursor = if rows.len() as i64 > limit {
        rows.get(limit as usize - 1).map(encode_cursor)
    } else {
        None
    };
    let mut deployments: Vec<TargetAttempt> = rows
        .into_iter()
        .take(limit as usize)
        .map(|row| row.attempt(project))
        .collect();
    enrich_attempts(state, &app, access, &mut deployments).await?;
    Ok(DeploymentPage {
        deployments,
        next_cursor,
    })
}

/// One target row plus its newest attempt's outcome, for the targets list.
#[derive(Debug, Clone, sqlx::FromRow)]
struct TargetListRow {
    id: String,
    app_id: String,
    kind: TargetKind,
    source_ref: String,
    desired_sha: Option<String>,
    current_generation: i64,
    serving_sha: Option<String>,
    serving_deployment_id: Option<String>,
    pinned_sha: Option<String>,
    pinned_reason: Option<PinReason>,
    created_at: String,
    updated_at: String,
    last_status: Option<String>,
    last_deployment_id: Option<String>,
}

/// MCP/HTTP shared read: the project's production target plus one row per
/// preview source ref, each with its newest attempt's outcome. Needs
/// `project:read` on the project.
pub async fn list_targets(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<Vec<TargetSummary>, ApiError> {
    let app =
        super::projects::resolve_scoped_project(&state.pool, access, project, require_project_read)
            .await?;
    let project = app.id.as_str();
    let rows: Vec<TargetListRow> = sqlx::query_as(
        "SELECT t.id, t.app_id, t.kind, t.source_ref, t.desired_sha, \
         t.current_generation, t.serving_sha, t.serving_deployment_id, \
         t.pinned_sha, t.pinned_reason, t.created_at, t.updated_at, \
         (SELECT d.status FROM target_deployment d WHERE d.target_id = t.id \
          ORDER BY d.created_at DESC, d.id DESC LIMIT 1) AS last_status, \
         (SELECT d.id FROM target_deployment d WHERE d.target_id = t.id \
          ORDER BY d.created_at DESC, d.id DESC LIMIT 1) AS last_deployment_id \
         FROM deployment_target t WHERE t.app_id = ? ORDER BY t.source_ref",
    )
    .bind(project)
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;
    Ok(rows
        .into_iter()
        .map(|row| TargetSummary {
            id: row.id,
            project_id: row.app_id,
            kind: row.kind.as_str().to_string(),
            source_ref: row.source_ref,
            desired_sha: row.desired_sha,
            serving_sha: row.serving_sha,
            serving_deployment_id: row.serving_deployment_id,
            current_generation: row.current_generation,
            pinned_sha: row.pinned_sha,
            pinned_reason: row.pinned_reason.map(|reason| reason.as_str().to_string()),
            last_status: row.last_status,
            last_deployment_id: row.last_deployment_id,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
        .collect())
}
