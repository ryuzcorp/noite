//! Typed project and deployment reads (Farol stack spec §4, §10).
//!
//! Four read-only routes over the projects already stored in runner SQLite:
//! `GET /api/v1/projects`, `GET /api/v1/projects/{project_id}`,
//! `GET /api/v1/projects/{project_id}/deployments/{deployment_id}` and the same
//! deployment's `/log`. Every read needs `Scope::ProjectRead` on the project;
//! the deployment reads additionally pin the row to the project: a missing
//! row and a row owned by another project both read as 404, so one project
//! can never observe another's deployments.
//!
//! A `{deployment_id}` names a target attempt or a v1 production deploy
//! row. Attempt ids read the attempt itself; v1 ids serve the v1 row (its
//! own id, `DeployStatus` vocabulary and stored build log), reporting the
//! coordinates of the attempt that drove the row where one exists. The push
//! pipeline writes both rows for one run and links them, so a client polling
//! the id `waitForDeploy` handed back (`success` + full log) and a client
//! polling the trigger's attempt id (`serving` + its own run's log) both
//! resolve to the run that actually drove them.
//!
//! The same typed reads back the MCP tools (`list_projects`, `get_project`,
//! `deploy_status`, `deploy_log`): the REST handlers below are thin adapters
//! over the shared callbacks, so HTTP and MCP cannot disagree. Payloads are
//! dedicated DTOs, never raw [`crate::models::App`]: the list query projects
//! only DTO columns (no fleet buckets, git prefixes, keys, import sources,
//! or deployed configs), and nothing invents a desired SHA. Attempt fields
//! report the actual persisted target lifecycle (`TargetDeployStatus`);
//! v1-served rows report the actual persisted deploy lifecycle
//! (`DeployStatus`).
//!
//! Scope is verified before any existence lookup: a grant that cannot read
//! a project gets 403 whether or not the row exists, so scope failures are
//! never a project oracle. Listing branches on [`Resource`]: an
//! instance-scoped grant pages the whole table through a bounded keyset
//! (`WHERE slug > ? ORDER BY slug LIMIT limit+1`), a project-scoped grant
//! narrows to its single project row, and a target-scoped grant sees an
//! empty list (a target grant never confers project-level reads).

use std::collections::BTreeMap;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, patch, post},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::{Access, Resource, Scope};
use crate::db::labels as project_labels;
use crate::deployment_target::TargetDeployStatus;
use crate::models::{AppStatus, DesiredState};
use crate::protection::{self, ProjectProtection};
use crate::AppState;

use super::farol_ops::PutLimitsBody;

/// Default page size for `GET /api/v1/projects`.
const DEFAULT_LIMIT: u16 = 50;
/// Hard cap: one page never carries more than this many projects.
const MAX_LIMIT: u16 = 100;

/// The DTO columns of one project row: identity, lifecycle, serving SHA,
/// timestamps. No buckets, prefixes, ports, keys, configs, or secrets.
const PROJECT_COLS: &str = "id, slug, name, status, desired_state, \
     last_deploy_sha AS serving_sha, created_at, updated_at";

/// One app row projected to exactly the columns the API DTOs serve.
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

/// A project as the API serves it: identity plus the actual persisted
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
    /// Primary production URL: the first verified custom domain, else
    /// `https://<slug>.<base>`.
    pub url: String,
    /// Verified custom-domain hostnames.
    pub domains: Vec<String>,
    /// Public clone remote for the project's Git smart-HTTP repository
    /// (`git.<base>/<slug>`). Absent on the wire when Git HTTP is not
    /// publicly reachable: a tailscale-only tunnel or a disabled/blank Git
    /// public base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_url: Option<String>,
    /// Where the project's source comes from: `git` (imported from GitHub or
    /// deployed from Git), `void` (created or deployed through the Void upload
    /// contract), or `unlinked` (neither yet).
    pub source_mode: String,
    /// Newest deployment attempt for the project, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_deployment: Option<LastDeployment>,
    /// Row creation time (ISO-8601 UTC).
    pub created_at: String,
    /// Last row update (ISO-8601 UTC).
    pub updated_at: String,
    /// Last minute the edge counted a request for this project (adapter
    /// gap G-activity; minute resolution, ISO-8601 UTC). Sourced from the
    /// edge's exact per-minute buckets (`edge_minute`), so the value lags
    /// the counts pull by at most one tick. `None` (absent on the wire)
    /// when the edge never counted a request for this project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_request_at: Option<String>,
    /// External-owner labels (`outer.owner`, …). Noite stores and filters
    /// them but never interprets them. Absent on the wire for projects
    /// that carry none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

/// The newest deployment attempt attached to a project.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LastDeployment {
    pub id: String,
    pub status: String,
    pub sha: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_message: Option<String>,
}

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
    /// Close time of a terminal attempt (absent while in flight).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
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

/// Query shape of `GET /api/v1/projects`.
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
    /// Label filter `key=value`: only projects carrying the entry. Both
    /// sides must be non-empty; the key must be a valid label key.
    #[serde(default)]
    #[param(required = false)]
    pub label: Option<String>,
}

impl PageRequest {
    fn effective_limit(&self) -> usize {
        self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as usize
    }

    fn effective_cursor(&self) -> Option<&str> {
        self.cursor.as_deref().filter(|cursor| !cursor.is_empty())
    }

    /// Split `?label=k=v` into its entry, or complain about the shape.
    /// Scope failures stay 403s from the caller; a malformed filter is a
    /// 400 — it names no project either way.
    fn label_filter(&self) -> Result<Option<(String, String)>, ApiError> {
        let Some(raw) = self.label.as_deref().filter(|label| !label.is_empty()) else {
            return Ok(None);
        };
        let Some((key, value)) = raw.split_once('=') else {
            return Err(ApiError::bad("label filter must be key=value"));
        };
        if key.is_empty() || value.is_empty() || value.len() > 256 {
            return Err(ApiError::bad("label filter must be key=value"));
        }
        project_labels::validate_label_key(key)
            .map_err(|detail| ApiError::bad(format!("invalid label filter: {detail}")))?;
        Ok(Some((key.to_string(), value.to_string())))
    }
}

/// Route table for this module. The parent merges it into the combined
/// `/api/v1` router; it carries no auth of its own — the runner's scoped-grant
/// middleware places [`Access`] in `Extension` before these run.
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route(
            "/projects",
            get(list_projects_handler).post(create_project_handler),
        )
        .farol_route(
            "/projects/{project_id}",
            get(get_project_handler).delete(delete_project_handler),
        )
        .farol_route(
            "/projects/{project_id}/labels",
            patch(patch_project_labels_handler),
        )
        .farol_route(
            "/projects/{project_id}/protection",
            get(get_protection_handler).put(put_protection_handler),
        )
        .farol_route(
            "/projects/{project_id}/deployments/{deployment_id}",
            get(deployment_status_handler),
        )
        .farol_route(
            "/projects/{project_id}/deployments/{deployment_id}/log",
            get(deployment_log_handler),
        )
        .farol_route(
            "/projects/{project_id}/deployments/{deployment_id}/cancel",
            post(cancel_deployment_handler),
        )
        .farol_route(
            "/projects/{project_id}/deployments",
            post(trigger_deployment_handler),
        )
        .farol_route(
            "/projects/{project_id}/rollback",
            post(rollback_target_handler),
        )
        .farol_route(
            "/projects/{project_id}/sync-status",
            get(project_sync_status_handler),
        )
}

/// OpenAPI surface of this module: REST paths plus the schemas they serve.
/// The parent merges it into the combined OpenAPI document and supplies the
/// shared security scheme and error responses. (`PageRequest` is query
/// params only, so it stays out of the schema components.)
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        list_projects_handler,
        get_project_handler,
        create_project_handler,
        patch_project_labels_handler,
        delete_project_handler,
        deployment_status_handler,
        deployment_log_handler,
        cancel_deployment_handler,
        trigger_deployment_handler,
        rollback_target_handler,
        project_sync_status_handler,
        get_protection_handler,
        put_protection_handler
    ),
    components(schemas(
        Project,
        ProjectProtection,
        PutProtectionBody,
        ProjectPage,
        CreateProjectBody,
        PatchLabelsBody,
        ProjectLabels,
        DeploymentLog,
        LastDeployment,
        TargetAttempt,
        TriggerDeploymentBody,
        TriggerRollbackBody,
        ProjectSyncStatus
    ))
)]
pub(super) struct ProjectApi;

/// MCP/HTTP shared read: the projects this grant may see, keyset-paginated.
/// An instance grant pages the whole table; a project grant narrows to its
/// single row; a target grant sees an empty list. With `?label=k=v`, an
/// instance grant narrows to the projects carrying the entry, and a project
/// grant keeps its row only when it carries the entry.
///
/// Reads need `project:read` — or the service plane's `instance:projects`,
/// which sees every project the way an instance `project:read` does.
pub async fn list_projects(
    state: &AppState,
    access: &Access,
    page: PageRequest,
) -> Result<ProjectPage, ApiError> {
    let limit = page.effective_limit();
    let filter = page.label_filter()?;
    let mut page = match &access.resource {
        Resource::Instance => {
            require_instance_read(access)?;
            match filter {
                // `keyset_page` attaches labels itself, so the DTO query
                // stays column-exact.
                None => keyset_page(&state.pool, page.effective_cursor(), limit).await?,
                Some((key, value)) => {
                    filtered_page(&state.pool, &key, &value, page.effective_cursor(), limit).await?
                }
            }
        }
        Resource::Project { project_id } => {
            require_project_read(access, project_id)?;
            match project_lookup(&state.pool, project_id).await {
                Ok(row) => {
                    let labels = project_labels::list_labels(&state.pool, &row.id)
                        .await
                        .map_err(internal)?;
                    let visible = match &filter {
                        None => true,
                        Some((key, value)) => {
                            labels.get(key).map(String::as_str) == Some(value.as_str())
                        }
                    };
                    if !visible {
                        ProjectPage {
                            projects: Vec::new(),
                            next_cursor: None,
                        }
                    } else {
                        let mut project = project_from_row(&row, labels);
                        project.last_request_at =
                            crate::db::last_edge_minute(&state.pool, &project.id)
                                .await
                                .map_err(internal)?;
                        paginate(vec![project], page.effective_cursor(), limit)
                    }
                }
                Err(ApiError::NotFound(_)) => ProjectPage {
                    projects: Vec::new(),
                    next_cursor: None,
                },
                Err(e) => return Err(e),
            }
        }
        Resource::Target { .. } => ProjectPage {
            projects: Vec::new(),
            next_cursor: None,
        },
    };
    attach_project_extras(state, &mut page.projects).await?;
    Ok(page)
}

/// MCP/HTTP shared read: one project by id. Scope first (403), then
/// existence (404).
pub async fn get_project(state: &AppState, access: &Access, id: &str) -> Result<Project, ApiError> {
    let app = resolve_scoped_project(&state.pool, access, id, require_project_read).await?;
    let row = project_lookup(&state.pool, &app.id).await?;
    let labels = project_labels::list_labels(&state.pool, &row.id)
        .await
        .map_err(internal)?;
    let mut project = project_from_row(&row, labels);
    project.last_request_at = crate::db::last_edge_minute(&state.pool, &project.id)
        .await
        .map_err(internal)?;
    let mut projects = [project];
    attach_project_extras(state, &mut projects).await?;
    Ok(projects.into_iter().next().expect("single project"))
}

/// Service-plane project lifecycle (stack spec §§4.3, 4.9): create, label,
/// and delete projects through `instance:projects`. Scope is verified
/// before any existence lookup, so a grant that cannot manage projects gets
/// 403 whether or not the row exists. Mutations audit under
/// `project.create` / `project.labels` / `project.delete` (label values
/// never reach the audit trail — only the action and outcome do).
/// `POST /api/v1/projects` body: slug, display name, labels, and the key that
/// makes a retry safe.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreateProjectBody {
    /// DNS-safe handle; globally unique like every slug.
    pub slug: String,
    /// Display name.
    pub name: String,
    /// External-owner entries (`outer.owner`, …), validated like every
    /// label write.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Initial per-app limits, the same body `PUT .../limits` accepts.
    /// Omitted keeps the platform defaults; an explicit object needs
    /// `instance:limits` exactly as the separate mutation does.
    #[serde(default)]
    pub limits: Option<PutLimitsBody>,
    /// Initial edge state (`active | sleeping | held | suspended |
    /// expired`). Omitted means `active`; an explicit value needs
    /// `instance:state` exactly as the separate mutation does.
    #[serde(default)]
    pub state: Option<String>,
    /// Optional write embargo for a project created as a transfer
    /// destination. The state is forced to `held` and a durable embargo row
    /// commits with the app row.
    #[serde(default)]
    pub write_embargo: Option<WriteEmbargoBody>,
    /// Idempotency key (required): retrying with the same key returns the
    /// project the first request created instead of a second project.
    pub idempotency_key: String,
}

/// `POST /api/v1/projects` write-embargo descriptor. Only the generic
/// transfer-destination kind exists while the inbound import/abort path is
/// still local; an unknown kind is refused before any row.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WriteEmbargoBody {
    pub kind: String,
    pub operation_key: String,
}

/// `PATCH /api/v1/projects/{id}/labels` body: `set` upserts entries, `unset`
/// deletes them. The 16-entry cap applies to the merged result.
#[derive(Debug, Clone, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PatchLabelsBody {
    /// Entries to add or overwrite.
    #[serde(default)]
    pub set: BTreeMap<String, String>,
    /// Keys to remove. Unknown keys are ignored.
    #[serde(default)]
    pub unset: Vec<String>,
}

/// `PATCH …/labels` answer: the project's full label map after the patch.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProjectLabels {
    /// The project's labels after the patch.
    pub labels: BTreeMap<String, String>,
}

/// Max idempotency-key length, in bytes.
const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;

/// Audit one service-plane step. Best-effort like every audit write: a
/// failed append warns, never fails the call.
async fn audit_service_step(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &str,
    project_id: Option<&str>,
    outcome: &str,
) {
    if let Err(e) = crate::authority::write_audit(
        pool,
        &crate::authority::AuditEntry {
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
        tracing::warn!(action, error = %format!("{e:#}"), "audit append failed");
    }
}

/// Scope gate for the service-plane mutations: `instance:projects` on an
/// instance-scoped grant. Both halves are required: the resource check pins
/// the service plane to instance grants (a project-scoped grant never
/// manages projects, not even its own — the service plane is a separate
/// privilege from project membership), and the scope check names the exact
/// operation. Returns the trimmed project id the mutation acts on.
fn require_service_manage(access: &Access, project: &str) -> Result<String, ApiError> {
    let project = project.trim();
    if !matches!(access.resource, Resource::Instance) {
        return Err(ApiError::forbidden(
            "managing projects requires the instance:projects scope",
        ));
    }
    if access.allows(Scope::InstanceProjects, Some(project), None) {
        Ok(project.to_string())
    } else {
        Err(ApiError::forbidden(
            "managing projects requires the instance:projects scope",
        ))
    }
}

/// The initial policy a create body asks for, normalized to what it will
/// enforce: an omitted state is `active`, an omitted limit field is the
/// platform default, and an omitted indexing policy is `index`. The receipt
/// hash binds the key to this policy, so an explicit default and an omitted
/// field are the same request, while any real variation is a 409.
struct InitialPolicy {
    state: String,
    client_rpm: Option<i64>,
    app_rpm: Option<i64>,
    memory_mb: Option<i64>,
    cpu_max_percent: Option<i64>,
    pids_max: Option<i64>,
    sleep_after_s: Option<i64>,
    monthly_cap: Option<i64>,
    index_policy: String,
    log_retention_days: Option<i64>,
    backups_keep: Option<i64>,
}

impl InitialPolicy {
    fn is_default(&self) -> bool {
        self.state == "active"
            && self.client_rpm.is_none()
            && self.app_rpm.is_none()
            && self.memory_mb.is_none()
            && self.cpu_max_percent.is_none()
            && self.pids_max.is_none()
            && self.sleep_after_s.is_none()
            && self.monthly_cap.is_none()
            && self.index_policy == "index"
            && self.log_retention_days.is_none()
            && self.backups_keep.is_none()
    }
}

fn normalize_initial_policy(state: Option<&str>, limits: Option<&PutLimitsBody>) -> InitialPolicy {
    let limits = limits.cloned().unwrap_or_default();
    InitialPolicy {
        state: state.unwrap_or("active").to_string(),
        client_rpm: limits.client_rpm,
        app_rpm: limits.app_rpm,
        memory_mb: limits.memory_mb,
        cpu_max_percent: limits.cpu_max_percent,
        pids_max: limits.pids_max,
        sleep_after_s: limits.sleep_after_s,
        monthly_cap: limits.monthly_cap,
        index_policy: limits.index_policy.unwrap_or_else(|| "index".to_string()),
        log_retention_days: limits.log_retention_days,
        backups_keep: limits.backups_keep,
    }
}

/// Canonical hash of a create body: normalized slug and name plus the
/// labels in key order (`BTreeMap` iterates sorted), field-separated so
/// `("ab", "c")` and `("a", "bc")` never collide, then the normalized
/// initial policy. Two requests hash equal exactly when they would create
/// the same project with the same policy.
fn create_body_hash(
    slug: &str,
    name: &str,
    labels: &BTreeMap<String, String>,
    policy: &InitialPolicy,
) -> String {
    create_body_hash_for(slug, name, labels, policy, None)
}

fn create_body_hash_for(
    slug: &str,
    name: &str,
    labels: &BTreeMap<String, String>,
    policy: &InitialPolicy,
    embargo: Option<&WriteEmbargoBody>,
) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(slug.as_bytes());
    hasher.update([0]);
    hasher.update(name.as_bytes());
    hasher.update([0]);
    for (key, value) in labels {
        hasher.update(key.as_bytes());
        hasher.update([0]);
        hasher.update(value.as_bytes());
        hasher.update([0]);
    }
    // A default policy adds no bytes, so receipts written before initial
    // policy existed keep replaying. `0xff` cannot occur in the UTF-8 label
    // stream, so a policy can never be confused with a label entry.
    if !policy.is_default() {
        hasher.update([0xff]);
        hasher.update(policy.state.as_bytes());
        hasher.update([0]);
        for value in [
            policy.client_rpm,
            policy.app_rpm,
            policy.memory_mb,
            policy.cpu_max_percent,
            policy.pids_max,
            policy.sleep_after_s,
            policy.monthly_cap,
            policy.log_retention_days,
            policy.backups_keep,
        ] {
            match value {
                Some(v) => {
                    hasher.update([1]);
                    hasher.update(v.to_le_bytes());
                }
                None => hasher.update([0]),
            }
        }
        hasher.update([0]);
        hasher.update(policy.index_policy.as_bytes());
    }
    // A write embargo is part of the request identity: the same key with a
    // different operation key (or a plain create) is a 409, never an adoption
    // of an existing held project.
    if let Some(embargo) = embargo {
        hasher.update([0xfe]);
        hasher.update(embargo.kind.as_bytes());
        hasher.update([0]);
        hasher.update(embargo.operation_key.trim().as_bytes());
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// What one stored receipt means for this call.
enum ReceiptOutcome {
    /// No receipt, or a stale one naming a deleted project (removed, so
    /// the key becomes usable again): the caller proceeds as a fresh
    /// create.
    Absent,
    /// Same key, same principal, same body: return the first call's
    /// project, uncreated. Boxed: the DTO dwarfs the sibling variants.
    Replay(Box<Project>),
    /// Same key, different principal or different body: the caller must
    /// pick a fresh key. Carries the first call's project id for the
    /// audit trail.
    Mismatch(String),
}

/// Refuse to resume a pending project whose durable embargo does not match
/// the request. A plain held app (or a different operation) is never adopted;
/// the guard row is the proof, not the pending identity or held state.
async fn ensure_pending_embargo_matches(
    state: &AppState,
    app_id: &str,
    expected: Option<&crate::service::apps::CreateEmbargo>,
) -> Result<(), ApiError> {
    let guard = crate::db::embargo::get(&state.pool, app_id)
        .await
        .map_err(internal)?;
    match (expected, guard) {
        (None, None) => Ok(()),
        (Some(expected), Some(row))
            if row.kind == expected.kind && row.operation_key == expected.operation_key =>
        {
            Ok(())
        }
        (Some(_), _) => Err(ApiError::conflict_code(
            "project_create_embargo_mismatch",
            "the in-flight project was not created with this write embargo; use a fresh project key",
        )),
        (None, Some(_)) => Err(ApiError::conflict_code(
            "project_create_embargo_mismatch",
            "the in-flight project is a transfer destination; a plain create cannot adopt it",
        )),
    }
}

/// Load the receipt one idempotency key names and classify it for this
/// call: stale receipts are removed (`None` → `Absent`), live ones replay
/// only for the same principal asking for the same body.
async fn resolve_receipt(
    state: &AppState,
    access: &Access,
    idem_key: &str,
    body_hash: &str,
) -> Result<ReceiptOutcome, ApiError> {
    let pool = &state.pool;
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT project_id, principal_id, body_hash FROM project_create_idempotency \
         WHERE idem_key = ?",
    )
    .bind(idem_key)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    let Some((project_id, principal_id, stored_hash)) = row else {
        return Ok(ReceiptOutcome::Absent);
    };
    match project_lookup(pool, &project_id).await {
        Err(ApiError::NotFound(_)) => {
            sqlx::query("DELETE FROM project_create_idempotency WHERE idem_key = ?")
                .bind(idem_key)
                .execute(pool)
                .await
                .map_err(internal)?;
            Ok(ReceiptOutcome::Absent)
        }
        Err(e) => Err(e),
        Ok(row) => {
            if principal_id != access.principal_id || stored_hash != body_hash {
                return Ok(ReceiptOutcome::Mismatch(row.id.clone()));
            }
            let labels = project_labels::list_labels(pool, &row.id)
                .await
                .map_err(internal)?;
            let mut projects = [project_from_row(&row, labels)];
            attach_project_extras(state, &mut projects).await?;
            Ok(ReceiptOutcome::Replay(Box::new(
                projects.into_iter().next().expect("single project"),
            )))
        }
    }
}

/// The stable refusal when one idempotency key carries two different
/// requests: `code` is what clients match on (it survives the transport
/// edge's error mapping as JSON; the message is human context).
fn idempotency_mismatch() -> ApiError {
    ApiError::conflict_code(
        "idempotency_key_mismatch",
        "idempotency key was already used for a different request",
    )
}

/// MCP/HTTP shared mutation: create a project with slug, name, labels, and
/// an optional initial limits/state/embargo policy. Every value is validated
/// before the app row lands, and the requested edge state, consistent desire,
/// initial limits, and transfer embargo commit in the same transaction as the
/// app row. That is what lets a held transfer destination carry an initial
/// limits policy at all: the ordinary `PUT .../limits` writer correctly
/// refuses an embargoed project, so a post-create write could never succeed.
/// Neither narrows nor widens the create scope: an explicit limits/state
/// needs its own instance scope.
/// Returns the project and whether this call created it (a repeated
/// idempotency key returns the first call's project, uncreated).
pub async fn create_project(
    state: &AppState,
    access: &Access,
    body: CreateProjectBody,
) -> Result<(Project, bool), ApiError> {
    if !matches!(access.resource, Resource::Instance)
        || !access.allows(Scope::InstanceProjects, None, None)
    {
        audit_service_step(&state.pool, access, "project.create", None, "denied").await;
        return Err(ApiError::forbidden(
            "managing projects requires the instance:projects scope",
        ));
    }
    // An initial policy is exactly its separate mutation smuggled into
    // create: no scope is implied by `instance:projects`.
    if body.limits.is_some() && !access.allows(Scope::InstanceLimits, None, None) {
        audit_service_step(&state.pool, access, "project.create", None, "denied").await;
        return Err(ApiError::forbidden(
            "initial project limits require the instance:limits scope",
        ));
    }
    if (body.state.is_some() || body.write_embargo.is_some())
        && !access.allows(Scope::InstanceState, None, None)
    {
        audit_service_step(&state.pool, access, "project.create", None, "denied").await;
        return Err(ApiError::forbidden(
            "an initial project state requires the instance:state scope",
        ));
    }
    let initial_state = body.state.as_deref().map(str::trim);
    if let Some(next) = initial_state {
        if let Err(e) = crate::service::edge_state::validate_state(next) {
            audit_service_step(&state.pool, access, "project.create", None, "denied").await;
            return Err(e);
        }
    }
    let embargo = match body.write_embargo.as_ref() {
        None => None,
        Some(embargo) => {
            if embargo.kind != "transfer_destination" {
                audit_service_step(&state.pool, access, "project.create", None, "denied").await;
                return Err(ApiError::bad(format!(
                    "unknown write embargo kind {:?}",
                    embargo.kind
                )));
            }
            let operation_key = embargo.operation_key.trim();
            if operation_key.is_empty() || operation_key.len() > MAX_IDEMPOTENCY_KEY_LEN {
                audit_service_step(&state.pool, access, "project.create", None, "denied").await;
                return Err(ApiError::bad(
                    "writeEmbargo.operationKey is required (at most 128 bytes)",
                ));
            }
            if initial_state.is_some_and(|state| state != "held") {
                audit_service_step(&state.pool, access, "project.create", None, "denied").await;
                return Err(ApiError::bad("a transfer destination must be created held"));
            }
            Some(crate::service::apps::CreateEmbargo {
                kind: embargo.kind.clone(),
                operation_key: operation_key.to_string(),
                generation: crate::models::new_id(),
            })
        }
    };
    let initial_state = if embargo.is_some() {
        Some("held")
    } else {
        initial_state
    };
    if let Some(limits) = &body.limits {
        if let Err(e) = crate::service::limits::validate_set(
            state,
            limits.client_rpm,
            limits.app_rpm,
            limits.memory_mb,
            limits.cpu_max_percent,
            limits.pids_max,
            limits.sleep_after_s,
            limits.monthly_cap,
            limits.index_policy.as_deref(),
            limits.log_retention_days,
            limits.backups_keep,
        ) {
            audit_service_step(&state.pool, access, "project.create", None, "denied").await;
            return Err(e);
        }
    }
    let slug = body.slug.trim().to_lowercase();
    let name = body.name.trim().to_string();
    let idem_key = body.idempotency_key.trim().to_string();
    if slug.is_empty() || name.is_empty() {
        audit_service_step(&state.pool, access, "project.create", None, "denied").await;
        return Err(ApiError::bad("slug and name are required"));
    }
    if idem_key.is_empty() || idem_key.len() > MAX_IDEMPOTENCY_KEY_LEN {
        audit_service_step(&state.pool, access, "project.create", None, "denied").await;
        return Err(ApiError::bad(
            "idempotencyKey is required (at most 128 bytes)",
        ));
    }
    if let Err(detail) = project_labels::validate_labels(&body.labels) {
        audit_service_step(&state.pool, access, "project.create", None, "denied").await;
        return Err(ApiError::bad(format!("invalid labels: {detail}")));
    }
    // The body hash binds the key to one request: the same key + principal +
    // body replays, any variation (including the initial policy) is a 409.
    let policy = normalize_initial_policy(initial_state, body.limits.as_ref());
    let body_hash = if body.write_embargo.is_some() {
        create_body_hash_for(
            &slug,
            &name,
            &body.labels,
            &policy,
            body.write_embargo.as_ref(),
        )
    } else {
        create_body_hash(&slug, &name, &body.labels, &policy)
    };
    // Own the whole side-effecting mutation, from the receipt check through
    // creation and finalization: a control plane that times out or
    // disconnects drops only the waiter, so the project this key creates
    // still gets its labels, policy, and receipt instead of being stranded
    // with no way for a retry to identify it.
    let state = state.clone();
    let access = access.clone();
    let labels = body.labels.clone();
    let initial_limits = body.limits.as_ref().map(|limits| crate::db::NewLimits {
        client_rpm: limits.client_rpm,
        app_rpm: limits.app_rpm,
        memory_mb: limits.memory_mb,
        cpu_max_percent: limits.cpu_max_percent,
        pids_max: limits.pids_max,
        sleep_after_s: limits.sleep_after_s,
        monthly_cap: limits.monthly_cap,
        index_policy: limits
            .index_policy
            .as_deref()
            .unwrap_or("index")
            .to_string(),
        log_retention_days: limits.log_retention_days,
        backups_keep: limits.backups_keep,
    });
    let initial_state = initial_state.map(str::to_string);
    // The ordinary limits writer used to push the edge table after its own
    // commit; an initial policy now commits inside create, so do the same
    // best-effort push once the create is finished. A non-active create has
    // already pushed from `service::apps`; a duplicate is harmless.
    let push_edge = initial_limits.is_some();
    crate::service::detached::run(format!("create-request:{slug}"), async move {
        let out = create_project_inner(
            &state,
            &access,
            &slug,
            &name,
            &idem_key,
            &body_hash,
            &labels,
            initial_limits,
            initial_state.as_deref(),
            embargo,
        )
        .await;
        if out.is_ok() && push_edge {
            if let Err(e) = crate::host::edge_table::push_routes(&state.pool, &state.config).await {
                tracing::warn!(
                    slug = %slug,
                    error = %format!("{e:#}"),
                    "edge push after create with initial limits"
                );
            }
        }
        out
    })
    .await
}

/// Bounded in-process serialization for one idempotency key's create.
///
/// The runner owns the SQLite volume and the projects' store prefixes for
/// this deployment, so it is the only process that creates a project: an
/// in-process lock covers every create, and stripe collisions only serialize
/// two unrelated keys briefly. The database's unique keys remain the backstop
/// if a future layout ever allows a second writer. This is deliberately not
/// the WAL slug lock: that one is held inside `service::apps::create` and by
/// purge/delete, so reusing it here would deadlock nested create/delete.
const CREATE_KEY_SHARDS: usize = 64;

fn create_key_locks() -> &'static [tokio::sync::Mutex<()>] {
    static LOCKS: std::sync::LazyLock<[tokio::sync::Mutex<()>; CREATE_KEY_SHARDS]> =
        std::sync::LazyLock::new(|| std::array::from_fn(|_| tokio::sync::Mutex::new(())));
    &*LOCKS
}

/// Hold one key's stripe across the entire owned create: receipt and pending
/// reads, app creation, finalization, and compensation. A same-key retry waits
/// here instead of racing the first attempt's writes, and the receipt then
/// decides replay versus 409.
async fn lock_create_key(idem_key: &str) -> tokio::sync::MutexGuard<'static, ()> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    idem_key.hash(&mut hasher);
    let locks = create_key_locks();
    let shard = (hasher.finish() as usize) % locks.len();
    locks[shard].lock().await
}

/// Test rendezvous for the create pipeline: every hook is keyed by the
/// idempotency key so unrelated creates in other tests never see it.
#[cfg(test)]
mod test_hooks {
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock, Mutex, PoisonError};
    use tokio::sync::Notify;

    fn slots() -> &'static Mutex<HashMap<String, Arc<Notify>>> {
        static SLOTS: LazyLock<Mutex<HashMap<String, Arc<Notify>>>> =
            LazyLock::new(|| Mutex::new(HashMap::new()));
        &SLOTS
    }

    /// Fired once when an owned create attempt for `key` starts, before it
    /// takes the key lock, so a test can tell a blocked retry exists.
    pub(crate) fn attempt_started(key: &str) -> Arc<Notify> {
        slots()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(format!("start:{key}"))
            .or_default()
            .clone()
    }

    #[derive(Default)]
    pub(crate) struct FinalizeGate {
        pub(crate) reached: Notify,
        pub(crate) release: Notify,
    }

    fn gates() -> &'static Mutex<HashMap<String, Arc<FinalizeGate>>> {
        static GATES: LazyLock<Mutex<HashMap<String, Arc<FinalizeGate>>>> =
            LazyLock::new(|| Mutex::new(HashMap::new()));
        &GATES
    }

    /// Install the one-shot rendezvous `finalize_create` takes for `key`
    /// before applying labels: the first finalizer signals `reached` and
    /// waits for `release`.
    pub(crate) fn install_finalize_gate(key: &str) -> Arc<FinalizeGate> {
        let gate = Arc::new(FinalizeGate::default());
        gates()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.to_string(), gate.clone());
        gate
    }

    /// Take (and thereby consume) the gate one key installed, if any.
    pub(crate) fn take_finalize_gate(key: &str) -> Option<Arc<FinalizeGate>> {
        gates()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key)
    }

    fn start_gates() -> &'static Mutex<HashMap<String, Arc<FinalizeGate>>> {
        static GATES: LazyLock<Mutex<HashMap<String, Arc<FinalizeGate>>>> =
            LazyLock::new(|| Mutex::new(HashMap::new()));
        &GATES
    }

    /// Like [`install_finalize_gate`], but taken right after the key lock is
    /// held and before any receipt/pending read: tests can prove a competing
    /// request waits on the serialized create instead of racing its writes.
    pub(crate) fn install_start_gate(key: &str) -> Arc<FinalizeGate> {
        let gate = Arc::new(FinalizeGate::default());
        start_gates()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.to_string(), gate.clone());
        gate
    }

    pub(crate) fn take_start_gate(key: &str) -> Option<Arc<FinalizeGate>> {
        start_gates()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key)
    }
}

/// What one in-flight create identity means for this call.
enum PendingOutcome {
    /// No live identity under this key: proceed with a fresh create.
    Absent,
    /// The same principal and body are already creating this project: finish
    /// that exact project. A different project's slug is never adopted.
    Resume(String),
    /// The key already names another request: the caller needs a fresh key.
    Mismatch(String),
}

/// Load the in-flight create identity one idempotency key names and classify
/// it for this call, exactly like [`resolve_receipt`]: a row whose project
/// disappeared is stale and removed, and identity is principal plus body.
async fn resolve_pending(
    pool: &sqlx::SqlitePool,
    access: &Access,
    idem_key: &str,
    body_hash: &str,
) -> Result<PendingOutcome, ApiError> {
    let Some((project_id, principal_id, stored_hash)) =
        crate::db::get_create_pending(pool, idem_key)
            .await
            .map_err(internal)?
    else {
        return Ok(PendingOutcome::Absent);
    };
    match project_lookup(pool, &project_id).await {
        Err(ApiError::NotFound(_)) => {
            // Only this (key, project) identity is stale; a newer create may
            // already own the key, so never delete by key alone.
            crate::db::delete_create_pending(pool, idem_key, &project_id)
                .await
                .map_err(internal)?;
            Ok(PendingOutcome::Absent)
        }
        Err(e) => Err(e),
        Ok(row) => {
            if principal_id != access.principal_id || stored_hash != body_hash {
                return Ok(PendingOutcome::Mismatch(row.id));
            }
            Ok(PendingOutcome::Resume(row.id))
        }
    }
}

/// Refuse one key carrying two requests, auditing the refusal against the
/// project the first request owns.
async fn refuse_mismatch(state: &AppState, access: &Access, first_id: &str) -> ApiError {
    audit_service_step(
        &state.pool,
        access,
        "project.create",
        Some(first_id),
        "denied",
    )
    .await;
    idempotency_mismatch()
}

/// The owned create mutation. Runs detached from the HTTP caller; every
/// step after this point (receipt/pending resolution, app creation, labels,
/// policy, receipt, compensation) survives a dropped caller.
#[allow(clippy::too_many_arguments)]
async fn create_project_inner(
    state: &AppState,
    access: &Access,
    slug: &str,
    name: &str,
    idem_key: &str,
    body_hash: &str,
    labels: &BTreeMap<String, String>,
    initial_limits: Option<crate::db::NewLimits>,
    initial_state: Option<&str>,
    embargo: Option<crate::service::apps::CreateEmbargo>,
) -> Result<(Project, bool), ApiError> {
    #[cfg(test)]
    test_hooks::attempt_started(idem_key).notify_one();
    // One key's whole create runs alone: a same-key retry waits here rather
    // than racing this attempt's receipt/pending/finalization, so it always
    // observes either the finished receipt or this attempt's pending row.
    let _key_guard = lock_create_key(idem_key).await;
    #[cfg(test)]
    if let Some(gate) = test_hooks::take_start_gate(idem_key) {
        gate.reached.notify_one();
        gate.release.notified().await;
    }
    // A retry returns the first call's project before touching anything; a
    // pending identity surviving beside a receipt is stale cleanup.
    match resolve_receipt(state, access, idem_key, body_hash).await? {
        ReceiptOutcome::Replay(project) => {
            let id = project.id.clone();
            let _ = crate::db::delete_create_pending(&state.pool, idem_key, &id).await;
            audit_service_step(&state.pool, access, "project.create", Some(&id), "ok").await;
            return Ok((*project, false));
        }
        ReceiptOutcome::Mismatch(first_id) => {
            return Err(refuse_mismatch(state, access, &first_id).await);
        }
        ReceiptOutcome::Absent => {}
    }
    // An in-flight identity with this key names the project a crashed or
    // dropped earlier attempt created: finish that project, never adopt a
    // different one that happens to hold the slug.
    match resolve_pending(&state.pool, access, idem_key, body_hash).await? {
        PendingOutcome::Resume(project_id) => {
            ensure_pending_embargo_matches(state, &project_id, embargo.as_ref()).await?;
            return finalize_create(
                state,
                access,
                &project_id,
                labels,
                idem_key,
                body_hash,
                false,
            )
            .await;
        }
        PendingOutcome::Mismatch(first_id) => {
            return Err(refuse_mismatch(state, access, &first_id).await);
        }
        PendingOutcome::Absent => {}
    }
    let identity = crate::service::apps::CreateIdentity {
        idem_key: idem_key.to_string(),
        principal_id: access.principal_id.clone(),
        body_hash: body_hash.to_string(),
    };
    let app = match crate::service::apps::create_with_identity(
        state,
        name,
        slug,
        None,
        None,
        Some(identity),
        initial_state,
        embargo.clone(),
        initial_limits.as_ref(),
    )
    .await
    {
        Ok(app) => app,
        Err(ApiError::Conflict(_)) => {
            // A concurrent create won the slug while this call created
            // nothing: converge to this key's receipt or in-flight
            // identity instead of a bare conflict — unless the key
            // belongs to another request.
            match resolve_receipt(state, access, idem_key, body_hash).await? {
                ReceiptOutcome::Replay(project) => {
                    let id = project.id.clone();
                    let _ = crate::db::delete_create_pending(&state.pool, idem_key, &id).await;
                    audit_service_step(&state.pool, access, "project.create", Some(&id), "ok")
                        .await;
                    return Ok((*project, false));
                }
                ReceiptOutcome::Mismatch(first_id) => {
                    return Err(refuse_mismatch(state, access, &first_id).await);
                }
                ReceiptOutcome::Absent => {}
            }
            match resolve_pending(&state.pool, access, idem_key, body_hash).await? {
                PendingOutcome::Resume(project_id) => {
                    ensure_pending_embargo_matches(state, &project_id, embargo.as_ref()).await?;
                    return finalize_create(
                        state,
                        access,
                        &project_id,
                        labels,
                        idem_key,
                        body_hash,
                        false,
                    )
                    .await;
                }
                PendingOutcome::Mismatch(first_id) => {
                    return Err(refuse_mismatch(state, access, &first_id).await);
                }
                PendingOutcome::Absent => {}
            }
            audit_service_step(&state.pool, access, "project.create", None, "failed").await;
            return Err(ApiError::conflict("slug already taken"));
        }
        Err(e) => {
            audit_service_step(&state.pool, access, "project.create", None, "failed").await;
            return Err(e);
        }
    };
    finalize_create(state, access, &app.id, labels, idem_key, body_hash, true).await
}

/// Apply the labels to the project this key owns, then record the
/// receipt and drop the in-flight identity. Shared by a fresh create and by a
/// retry resuming a project a crash left half-initialized. The requested
/// initial edge state, its desire, and any initial limits were committed with
/// the app row, so this path never re-writes lifecycle or policy and cannot
/// reopen a concurrently held or quiesced project.
#[allow(clippy::too_many_arguments)]
async fn finalize_create(
    state: &AppState,
    access: &Access,
    app_id: &str,
    labels: &BTreeMap<String, String>,
    idem_key: &str,
    body_hash: &str,
    created: bool,
) -> Result<(Project, bool), ApiError> {
    #[cfg(test)]
    if let Some(gate) = test_hooks::take_finalize_gate(idem_key) {
        gate.reached.notify_one();
        gate.release.notified().await;
    }
    if let Err(e) = project_labels::replace_labels(&state.pool, app_id, labels).await {
        return compensate_failed_finalize(
            state,
            access,
            app_id,
            idem_key,
            body_hash,
            "labels",
            &e.to_string(),
        )
        .await;
    }
    // The initial limit policy is already committed with the app row, in the
    // create transaction that also wrote the state/desire and any embargo.
    // There is no post-create policy write here: the ordinary limits writer
    // sits behind the fence and must keep refusing an embargoed destination,
    // and a resumed create finds the rows its own transaction committed.
    let mut created = created;
    // Record the receipt last, but never overwrite an existing one: a
    // concurrent finalize of the same project leaves this key's receipt
    // naming it, and a different project's receipt is the winner to answer.
    let inserted = sqlx::query(
        "INSERT INTO project_create_idempotency (idem_key, project_id, principal_id, body_hash, \
         created_at) VALUES (?, ?, ?, ?, ?) ON CONFLICT(idem_key) DO NOTHING",
    )
    .bind(idem_key)
    .bind(app_id)
    .bind(&access.principal_id)
    .bind(body_hash)
    .bind(crate::models::now_iso())
    .execute(&state.pool)
    .await
    .map_err(internal)?;
    if inserted.rows_affected() == 0 {
        match resolve_receipt(state, access, idem_key, body_hash).await? {
            // A concurrent finalize of this same project already recorded
            // it: this call still answers the project, just not as creator.
            ReceiptOutcome::Replay(project) if project.id == app_id => {
                created = false;
            }
            ReceiptOutcome::Replay(project) => {
                // The key belongs to another project: drop the duplicate
                // this attempt created and answer the winner.
                let _ = crate::db::delete_create_pending(&state.pool, idem_key, app_id).await;
                let _ = crate::service::apps::delete(state, app_id).await;
                let id = project.id.clone();
                audit_service_step(&state.pool, access, "project.create", Some(&id), "ok").await;
                return Ok((*project, false));
            }
            ReceiptOutcome::Mismatch(first_id) => {
                // The key belongs to another request: this attempt's app is
                // the duplicate, so drop it and its identity before 409.
                let _ = crate::db::delete_create_pending(&state.pool, idem_key, app_id).await;
                let _ = crate::service::apps::delete(state, app_id).await;
                return Err(refuse_mismatch(state, access, &first_id).await);
            }
            ReceiptOutcome::Absent => {
                // The conflicting receipt vanished (its project was deleted)
                // between the insert and this read. Keep the in-flight
                // identity so a retry can finish instead of claiming the
                // project with no receipt.
                return Err(ApiError::internal(
                    "project created but its idempotency receipt was lost; retry the create",
                ));
            }
        }
    }
    crate::db::delete_create_pending(&state.pool, idem_key, app_id)
        .await
        .map_err(internal)?;
    let row = project_lookup(&state.pool, app_id).await?;
    let labels = project_labels::list_labels(&state.pool, app_id)
        .await
        .map_err(internal)?;
    let mut projects = [project_from_row(&row, labels)];
    attach_project_extras(state, &mut projects).await?;
    let project = projects.into_iter().next().expect("single project");
    audit_service_step(
        &state.pool,
        access,
        "project.create",
        Some(&project.id),
        "ok",
    )
    .await;
    Ok((project, created))
}

/// Compensate a finalize step that failed after the app row landed. A
/// receipt that already names this app means another finalizer completed it:
/// answer that project and delete nothing. A receipt naming another project
/// makes this app the duplicate, so it goes. Only a key with no receipt gets
/// its failed app and pending identity removed.
#[allow(clippy::too_many_arguments)]
async fn compensate_failed_finalize(
    state: &AppState,
    access: &Access,
    app_id: &str,
    idem_key: &str,
    body_hash: &str,
    what: &str,
    detail: &str,
) -> Result<(Project, bool), ApiError> {
    tracing::warn!(
        app_id = %app_id,
        step = %what,
        error = %detail,
        "create step failed; reconciling the just-created project"
    );
    match resolve_receipt(state, access, idem_key, body_hash).await? {
        ReceiptOutcome::Replay(project) if project.id == app_id => {
            // A live receipt names this project: it is finished, not failed.
            let _ = crate::db::delete_create_pending(&state.pool, idem_key, app_id).await;
            audit_service_step(&state.pool, access, "project.create", Some(app_id), "ok").await;
            Ok((*project, false))
        }
        ReceiptOutcome::Replay(project) => {
            // The key belongs to another project: this app is the duplicate.
            let _ = crate::db::delete_create_pending(&state.pool, idem_key, app_id).await;
            let _ = crate::service::apps::delete(state, app_id).await;
            let id = project.id.clone();
            audit_service_step(&state.pool, access, "project.create", Some(&id), "ok").await;
            Ok((*project, false))
        }
        ReceiptOutcome::Mismatch(first_id) => {
            let _ = crate::db::delete_create_pending(&state.pool, idem_key, app_id).await;
            let _ = crate::service::apps::delete(state, app_id).await;
            Err(refuse_mismatch(state, access, &first_id).await)
        }
        ReceiptOutcome::Absent => {
            let _ = crate::db::delete_create_pending(&state.pool, idem_key, app_id).await;
            let _ = crate::service::apps::delete(state, app_id).await;
            audit_service_step(
                &state.pool,
                access,
                "project.create",
                Some(app_id),
                "failed",
            )
            .await;
            Err(ApiError::internal(format!(
                "project created but its {what} failed; retry the create"
            )))
        }
    }
}

/// MCP/HTTP shared mutation: merge a label patch onto a project.
pub async fn patch_project_labels(
    state: &AppState,
    access: &Access,
    project: &str,
    body: PatchLabelsBody,
) -> Result<ProjectLabels, ApiError> {
    // Scope first: a grant that cannot manage projects learns nothing
    // about whether the row exists.
    let project = require_service_manage(access, project)?;
    let app = resolve_project(&state.pool, &project).await?;
    let row = project_lookup(&state.pool, &app.id).await?;
    for (key, value) in &body.set {
        if let Err(detail) = project_labels::validate_label_key(key)
            .and_then(|()| project_labels::validate_label_value(value))
        {
            audit_service_step(
                &state.pool,
                access,
                "project.labels",
                Some(&row.id),
                "denied",
            )
            .await;
            return Err(ApiError::bad(format!("invalid labels: {detail}")));
        }
    }
    for key in &body.unset {
        if let Err(detail) = project_labels::validate_label_key(key) {
            audit_service_step(
                &state.pool,
                access,
                "project.labels",
                Some(&row.id),
                "denied",
            )
            .await;
            return Err(ApiError::bad(format!("invalid labels: {detail}")));
        }
    }
    let merged = project_labels::merge_labels(&state.pool, &row.id, &body.set, &body.unset)
        .await
        .map_err(internal)?;
    if let Err(detail) = project_labels::validate_labels(&merged) {
        audit_service_step(
            &state.pool,
            access,
            "project.labels",
            Some(&row.id),
            "denied",
        )
        .await;
        return Err(ApiError::bad(format!("invalid labels: {detail}")));
    }
    audit_service_step(&state.pool, access, "project.labels", Some(&row.id), "ok").await;
    Ok(ProjectLabels { labels: merged })
}

/// MCP/HTTP shared mutation: delete a project through the same path as the
/// app delete — fleets stop, the row goes with its purge tombstone and
/// revoking scoped keys, and the background wipe clears local dirs plus the
/// `git/`, `fleets/`, and `envs/` S3 prefixes, telemetry, and edge routes
/// (see `service::apps::delete` and `host::purge::purge_slug`).
pub async fn delete_project(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<crate::service::apps::Deletion, ApiError> {
    let project = require_service_manage(access, project)?;
    let project = resolve_project(&state.pool, &project).await?.id;
    match crate::service::apps::delete(state, &project).await {
        Ok(deletion) => {
            audit_service_step(
                &state.pool,
                access,
                "project.delete",
                Some(&project),
                match deletion {
                    crate::service::apps::Deletion::Done => "ok",
                    crate::service::apps::Deletion::InProgress => "accepted",
                },
            )
            .await;
            Ok(deletion)
        }
        Err(e @ ApiError::Conflict(_)) | Err(e @ ApiError::NotFound(_)) => Err(e),
        Err(e) => {
            audit_service_step(
                &state.pool,
                access,
                "project.delete",
                Some(&project),
                "failed",
            )
            .await;
            Err(e)
        }
    }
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
    let app = resolve_scoped_project(&state.pool, access, project, require_project_read).await?;
    let mut attempt = match resolve_deployment(&state.pool, &app.id, deployment).await? {
        ResolvedDeployment::Attempt(attempt) => attempt,
        ResolvedDeployment::V1(row) => attempt_from_v1(&state.pool, &app.id, &row).await?,
    };
    let mut attempts = [attempt];
    enrich_attempts(state, &app, access, &mut attempts).await?;
    attempt = attempts.into_iter().next().expect("single attempt");
    Ok(attempt)
}

/// MCP/HTTP shared mutation: cancel one in-flight deployment attempt. Needs
/// `project:deploy` on the project; the shared Void cancel core owns the
/// token trip and guarded row write. A terminal (or otherwise uncancellable)
/// attempt answers 409 `not_cancellable`, and an accepted cancel returns the
/// updated attempt in the same shape as `GET .../deployments/{id}`.
pub async fn cancel_deployment(
    state: &AppState,
    access: &Access,
    project: &str,
    deployment: &str,
) -> Result<TargetAttempt, ApiError> {
    let app = resolve_scoped_project(&state.pool, access, project, require_project_deploy).await?;
    let row = crate::deployment_target::get_deployment(&state.pool, deployment.trim())
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("deployment not found"))?;
    let target = crate::deployment_target::get_target(&state.pool, &row.target_id)
        .await
        .map_err(internal)?
        .filter(|target| target.app_id == app.id)
        .ok_or_else(|| ApiError::not_found("deployment not found"))?;
    match super::void_platform::ops::cancel_attempt(state, access, &app, &target.id, &row).await {
        Ok(super::void_platform::ops::CancelAttemptOutcome::Cancelled) => {
            deployment_status(state, access, &app.id, &row.id).await
        }
        Ok(super::void_platform::ops::CancelAttemptOutcome::Refused { message, .. }) => {
            Err(ApiError::conflict_code("not_cancellable", message))
        }
        Err(e) => Err(internal(e)),
    }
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
    let app = resolve_scoped_project(&state.pool, access, project, require_project_read).await?;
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
        finished_at: None,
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
        finished_at: None,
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
    let app = resolve_scoped_project(&state.pool, access, project, require_project_deploy).await?;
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
    let app = resolve_scoped_project(&state.pool, access, project, require_project_deploy).await?;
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
    let app = resolve_scoped_project(&state.pool, access, project, require_project_read).await?;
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
    let ids: Vec<String> = rows.iter().take(limit).map(|row| row.id.clone()).collect();
    let labels = project_labels::list_labels_for(pool, &ids)
        .await
        .map_err(internal)?;
    let mut page: Vec<Project> = rows
        .iter()
        .take(limit)
        .map(|row| project_from_row(row, labels.get(&row.id).cloned().unwrap_or_default()))
        .collect();
    attach_last_requested(pool, &mut page).await?;
    let next_cursor = has_more
        .then(|| page.last().map(|project| project.slug.clone()))
        .flatten();
    Ok(ProjectPage {
        projects: page,
        next_cursor,
    })
}

/// One page of the projects carrying `key = value`, in slug order. Label
/// cardinality is small (at most 16 entries per project), so the match set
/// loads whole and pages in memory; the cursor keeps its keyset meaning.
async fn filtered_page(
    pool: &sqlx::SqlitePool,
    key: &str,
    value: &str,
    cursor: Option<&str>,
    limit: usize,
) -> Result<ProjectPage, ApiError> {
    let mut ids = project_labels::projects_with_label(pool, key, value)
        .await
        .map_err(internal)?;
    ids.sort();
    ids.dedup();
    let mut projects = Vec::with_capacity(ids.len());
    for id in ids {
        // A label row whose app row is gone (a cascade still in flight)
        // reads as absent, never as a row from another project.
        let sql = format!("SELECT {PROJECT_COLS} FROM app WHERE id = ? LIMIT 1");
        let row: Option<ProjectRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(&id)
            .fetch_optional(pool)
            .await
            .map_err(internal)?;
        if let Some(row) = row {
            let labels = project_labels::list_labels(pool, &row.id)
                .await
                .map_err(internal)?;
            projects.push(project_from_row(&row, labels));
        }
    }
    // Label match sets are small (≤16 labels per project), so one batched
    // activity lookup covers the whole set before keyset pagination slices
    // it — the cursor still positions over the full match order.
    attach_last_requested(pool, &mut projects).await?;
    Ok(paginate(projects, cursor, limit))
}

/// Central project resolver: address a project by id or slug, with ids
/// winning on collision. Trims the key so padded path/query input resolves
/// like the v1 reads. Datastore failures fail closed with a generic message;
/// the detail goes to the runner log, never the client.
pub(crate) async fn resolve_project(
    pool: &sqlx::SqlitePool,
    key: &str,
) -> Result<crate::models::App, ApiError> {
    let key = key.trim();
    if let Some(app) = crate::db::get_app(pool, key).await.map_err(internal)? {
        return Ok(app);
    }
    if let Some(app) = crate::db::get_app_by_slug(pool, key)
        .await
        .map_err(internal)?
    {
        return Ok(app);
    }
    Err(ApiError::not_found("project not found"))
}

/// Load one project row (DTO columns only) or answer 404, resolving either
/// the project id or its slug through [`resolve_project`].
async fn project_lookup(pool: &sqlx::SqlitePool, id: &str) -> Result<ProjectRow, ApiError> {
    let app = resolve_project(pool, id).await?;
    let sql = format!("SELECT {PROJECT_COLS} FROM app WHERE id = ? LIMIT 1");
    let row: Option<ProjectRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(&app.id)
        .fetch_optional(pool)
        .await
        .map_err(internal)?;
    row.ok_or_else(|| ApiError::not_found("project not found"))
}

/// Resolve a project for a scoped read/mutation: look up the row first so a
/// slug is canonicalized to its project id, then enforce the scope against
/// that canonical id. For project/target grants, an unknown key outside the
/// grant's own project still answers 403, never a 404 oracle.
pub(crate) async fn resolve_scoped_project(
    pool: &sqlx::SqlitePool,
    access: &Access,
    project: &str,
    check: impl FnOnce(&Access, &str) -> Result<(), ApiError>,
) -> Result<crate::models::App, ApiError> {
    let key = project.trim();
    match resolve_project(pool, key).await {
        Ok(app) => {
            check(access, &app.id)?;
            Ok(app)
        }
        // Scope before existence: when the key names no row, the scope gate
        // still decides 403 vs 404, so a grant that cannot read never learns
        // whether the project exists.
        Err(ApiError::NotFound(_)) => match check(access, key) {
            Ok(()) => Err(ApiError::not_found("project not found")),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// Truncate to at most `max` bytes on a UTF-8 character boundary: commit
/// subjects/authors are pusher-controlled and stay bounded in every read.
fn truncate_utf8(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_string();
    }
    let mut end = max;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

/// `PUT /api/v1/projects/{project_id}/protection` body. Both fields are
/// optional: a present field replaces that setting, an absent one leaves it
/// unchanged (so `{"protected": false}` does not wipe the allowed groups).
#[derive(Debug, Clone, Default, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PutProtectionBody {
    /// Whether project hosts require a Noite ID session before reaching the
    /// Worker.
    #[serde(default)]
    pub protected: Option<bool>,
    /// Noite ID group ids allowed to enter; an empty list (or absent on a
    /// new project) admits every active Noite ID user. `allowed_groups` is
    /// accepted as an alias on the wire.
    #[serde(default, alias = "allowed_groups")]
    pub allowed_groups: Option<Vec<String>>,
}

/// `GET /api/v1/projects/{project_id}/protection`: the project's Void access
/// protection settings (`project:read`).
#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/protection",
    params(("project_id" = String, Path, description = "Project id")),
    responses((status = 200, description = "Per-project Void access protection settings", body = ProjectProtection)),
    security(("grant" = []))
)]
pub(crate) async fn get_protection_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Result<Json<ProjectProtection>, ApiError> {
    let app =
        resolve_scoped_project(&state.pool, &access, &project_id, require_project_read).await?;
    protection::apply_schema(&state.pool)
        .await
        .map_err(internal)?;
    protection::get(&state.pool, &app.id)
        .await
        .map(Json)
        .map_err(internal)
}

/// `PUT /api/v1/projects/{project_id}/protection`: change the project's
/// Void access protection (`project:deploy`, the highest project-scoped
/// mutation scope). Applies without a redeploy — the edge asks the runner
/// on every request to a Void project host.
#[utoipa::path(
    put,
    path = "/api/v1/projects/{project_id}/protection",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = PutProtectionBody,
    responses((status = 200, description = "Updated protection settings", body = ProjectProtection)),
    security(("grant" = []))
)]
pub(crate) async fn put_protection_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<PutProtectionBody>,
) -> Result<Json<ProjectProtection>, ApiError> {
    let app =
        resolve_scoped_project(&state.pool, &access, &project_id, require_project_deploy).await?;
    protection::apply_schema(&state.pool)
        .await
        .map_err(internal)?;
    let previous = protection::get(&state.pool, &app.id)
        .await
        .map_err(internal)?;
    let mut current = previous.clone();
    if let Some(protected) = body.protected {
        current.protected = protected;
    }
    if let Some(groups) = body.allowed_groups {
        current.allowed_groups = protection::normalize_groups(&groups).map_err(ApiError::bad)?;
    }
    if let Err(error) = protection::set_with_edge(&state, &app.id, &previous, &current).await {
        match error {
            protection::SetProtectionError::Db(error) => return Err(internal(error)),
            protection::SetProtectionError::Edge => {
                audit_mutation(
                    &state.pool,
                    &access,
                    "project.protection",
                    &app.id,
                    None,
                    None,
                    "edge_push_failed",
                )
                .await;
                return Err(ApiError::internal_fixed("edge route update failed"));
            }
        }
    }
    audit_mutation(
        &state.pool,
        &access,
        "project.protection",
        &app.id,
        None,
        None,
        "ok",
    )
    .await;
    Ok(Json(current))
}

/// Commit metadata from the project's git mirror via the forge reads: the
/// commit subject (first line) and author name, capped for transport, or
/// `None` when the SHA is malformed or the mirror/commit is unavailable.
async fn commit_meta_in(mirror: &std::path::Path, sha: &str) -> Option<(String, String)> {
    let sha = sha.trim();
    if sha.len() != 40 || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let log = crate::host::forge::log_at(mirror, sha, None, 0, Some(1))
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
fn actor_display(raw: &str) -> Option<String> {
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

/// Fill deployment metadata (commit subject/author, actor, finishedAt) on a
/// set of attempts, reading the project mirror at most once and each SHA at
/// most once.
pub(crate) async fn enrich_attempts(
    state: &crate::AppState,
    app: &crate::models::App,
    access: &Access,
    attempts: &mut [TargetAttempt],
) -> Result<(), ApiError> {
    if attempts.is_empty() {
        return Ok(());
    }
    let mut mirror: Option<Option<std::path::PathBuf>> = None;
    let mut cache: std::collections::HashMap<String, Option<(String, String)>> =
        std::collections::HashMap::new();
    for attempt in attempts.iter_mut() {
        let sha = attempt.sha.trim().to_string();
        if !sha.is_empty() {
            if !cache.contains_key(&sha) {
                if mirror.is_none() {
                    mirror = Some(crate::host::forge::read_mirror(state, &app.slug).await.ok());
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
        if attempt.actor.is_none() && matches!(access.resource, Resource::Instance) {
            attempt.actor = actor_for_attempt(&state.pool, &attempt.id).await;
        }
    }
    Ok(())
}

/// Fill the derived project fields (`url`, verified `domains`, and the newest
/// deployment) for a page or single project read.
pub(crate) async fn attach_project_extras(
    state: &crate::AppState,
    projects: &mut [Project],
) -> Result<(), ApiError> {
    if projects.is_empty() {
        return Ok(());
    }
    let base = state.config.base_domain.trim().trim_end_matches('.');
    let git_base = public_git_base(&state.config);
    let modes = project_source_modes(&state.pool, projects)
        .await
        .map_err(internal)?;
    for project in projects.iter_mut() {
        project.git_url = git_base
            .as_ref()
            .map(|origin| format!("{origin}/{}", project.slug));
        project.source_mode = modes
            .get(&project.id)
            .copied()
            .map(str::to_string)
            .unwrap_or_else(|| "unlinked".to_string());
        let mut domains: Vec<String> = crate::db::list_domains_for(&state.pool, &project.id)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|domain| domain.status.is_verified())
            .map(|domain| domain.hostname)
            .collect();
        domains.sort();
        project.url = domains
            .first()
            .map(|hostname| format!("https://{hostname}"))
            .unwrap_or_else(|| format!("https://{}.{}", project.slug, base));
        project.domains = domains;
        let row: Option<(String, String, String, String, String)> = sqlx::query_as(
            "SELECT d.id, d.status, d.sha, d.created_at, d.updated_at \
             FROM target_deployment d JOIN deployment_target t ON t.id = d.target_id \
             WHERE t.app_id = ? AND t.kind = 'production' \
             ORDER BY d.created_at DESC, d.id DESC LIMIT 1",
        )
        .bind(&project.id)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal)?;
        project.last_deployment = match row {
            Some((id, status, sha, created_at, updated_at)) => {
                let mirror = crate::host::forge::read_mirror(state, &project.slug)
                    .await
                    .ok();
                let commit_message = match mirror.as_deref() {
                    Some(path) => commit_meta_in(path, &sha).await.map(|(m, _)| m),
                    None => None,
                };
                Some(LastDeployment {
                    id,
                    status,
                    sha,
                    created_at,
                    updated_at,
                    commit_message,
                })
            }
            None => None,
        };
    }
    Ok(())
}

/// The public Git smart-HTTP origin for this install: `git.<base>` on the
/// same scheme/port the runner advertises its public app URLs with (plain
/// http on a localhost base or when `CADDY_AUTO_HTTPS=off`).
fn public_git_origin(config: &crate::config::Config) -> String {
    let base = config
        .tenant_bases()
        .into_iter()
        .next()
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| config.base_domain.clone());
    let host = format!("git.{base}").to_lowercase();
    if crate::config::is_localhost_domain(&config.base_domain) || !config.auto_https {
        if config.http_port == 80 {
            format!("http://{host}")
        } else {
            format!("http://{host}:{}", config.http_port)
        }
    } else if config.https_port == 443 {
        format!("https://{host}")
    } else {
        format!("https://{host}:{}", config.https_port)
    }
}

/// The public Git smart-HTTP base, or `None` when Git HTTP is not publicly
/// reachable: a tailscale-only tunnel (or external ingress without grants)
/// answers 404 for the `git.` edge route, and a blank `GIT_PUBLIC_BASE`
/// disables the remote.
fn public_git_base(config: &crate::config::Config) -> Option<String> {
    if ((config.external_ingress || config.tunnel_ingress)
        && config.tunnel_public_api == crate::host::tunnel::PublicApiMode::TailscaleOnly)
        || config.git_public_base.trim().is_empty()
    {
        return None;
    }
    Some(public_git_origin(config))
}

#[derive(Debug, sqlx::FromRow)]
struct ProjectSourceRow {
    app_id: String,
    is_void: i64,
    imported: i64,
    has_upload_deploy: i64,
    has_git_deploy: i64,
}

/// Classify each project's source mode from the existing Void marker, import
/// source and production/preview attempt intents (`upload` = Void, any other
/// intent = Git). A project with none of them is `unlinked`.
async fn project_source_modes(
    pool: &sqlx::SqlitePool,
    projects: &[Project],
) -> Result<std::collections::HashMap<String, &'static str>, sqlx::Error> {
    let mut out = std::collections::HashMap::with_capacity(projects.len());
    if projects.is_empty() {
        return Ok(out);
    }
    let ids: Vec<&str> = projects.iter().map(|project| project.id.as_str()).collect();
    let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT a.id AS app_id, \
         EXISTS(SELECT 1 FROM void_project v WHERE v.app_id = a.id) AS is_void, \
         (a.import_source IS NOT NULL) AS imported, \
         EXISTS(SELECT 1 FROM target_deployment d JOIN deployment_target t ON t.id = d.target_id \
                WHERE t.app_id = a.id AND d.intent = 'upload') AS has_upload_deploy, \
         EXISTS(SELECT 1 FROM target_deployment d JOIN deployment_target t ON t.id = d.target_id \
                WHERE t.app_id = a.id AND d.intent <> 'upload') AS has_git_deploy \
         FROM app a WHERE a.id IN ({placeholders})"
    );
    let mut query = sqlx::query_as::<_, ProjectSourceRow>(sqlx::AssertSqlSafe(sql));
    for id in ids {
        query = query.bind(id);
    }
    for row in query.fetch_all(pool).await? {
        let mode = if row.is_void != 0 || row.has_upload_deploy != 0 {
            "void"
        } else if row.imported != 0 || row.has_git_deploy != 0 {
            "git"
        } else {
            "unlinked"
        };
        out.insert(row.app_id, mode);
    }
    Ok(out)
}

fn require_instance_read(access: &Access) -> Result<(), ApiError> {
    // The service plane's `instance:projects` sees every project the way an
    // instance `project:read` does (create/delete/labels imply listing what
    // those operations act on).
    if access.allows(Scope::ProjectRead, None, None)
        || access.allows(Scope::InstanceProjects, None, None)
    {
        Ok(())
    } else {
        Err(ApiError::forbidden("project not visible to this grant"))
    }
}

fn require_project_read(access: &Access, project_id: &str) -> Result<(), ApiError> {
    // `instance:projects` on an instance grant passes for any project id
    // (the `Resource::Instance` arm); on a project grant it stays inside
    // its own project, like `project:read`.
    if access.allows(Scope::ProjectRead, Some(project_id), None)
        || access.allows(Scope::InstanceProjects, Some(project_id), None)
    {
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

fn project_from_row(row: &ProjectRow, labels: BTreeMap<String, String>) -> Project {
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
        url: String::new(),
        domains: Vec::new(),
        git_url: None,
        source_mode: "unlinked".into(),
        last_deployment: None,
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
        // Read paths overwrite this from `edge_minute`; constructors only
        // (create, idempotency replay) serve projects the edge never saw.
        last_request_at: None,
        labels,
    }
}

/// Fill `last_request_at` on a page of projects with one batched lookup
/// (adapter gap G-activity). Projects the edge never counted keep `None`,
/// which stays absent on the wire.
async fn attach_last_requested(
    pool: &sqlx::SqlitePool,
    projects: &mut [Project],
) -> Result<(), ApiError> {
    let ids: Vec<String> = projects.iter().map(|p| p.id.clone()).collect();
    let latest = crate::db::last_edge_minutes(pool, &ids)
        .await
        .map_err(internal)?;
    for project in projects {
        project.last_request_at = latest.get(&project.id).cloned();
    }
    Ok(())
}

/// Datastore failure mapped for the client: the chain stays in the runner
/// log (with the query context), the body stays a generic 500.
fn internal(e: sqlx::Error) -> ApiError {
    tracing::warn!(error = %format!("{e:#}"), "farol_projects: datastore read failed");
    ApiError::internal("internal error")
}

#[utoipa::path(
    get,
    path = "/api/v1/projects",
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
    path = "/api/v1/projects/{project_id}",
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
    post,
    path = "/api/v1/projects",
    request_body = CreateProjectBody,
    responses(
        (status = 201, description = "The created project", body = Project),
        (status = 200, description = "The project the idempotency key already created", body = Project)
    ),
    security(("grant" = []))
)]
async fn create_project_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Json(body): Json<CreateProjectBody>,
) -> Result<Response, ApiError> {
    let (project, created) = create_project(&state, &access, body).await?;
    if created {
        Ok((StatusCode::CREATED, Json(project)).into_response())
    } else {
        Ok(Json(project).into_response())
    }
}

#[utoipa::path(
    patch,
    path = "/api/v1/projects/{project_id}/labels",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = PatchLabelsBody,
    responses((status = 200, description = "The project's labels after the patch", body = ProjectLabels)),
    security(("grant" = []))
)]
async fn patch_project_labels_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<PatchLabelsBody>,
) -> Result<Json<ProjectLabels>, ApiError> {
    patch_project_labels(&state, &access, &project_id, body)
        .await
        .map(Json)
}

#[utoipa::path(
    delete,
    path = "/api/v1/projects/{project_id}",
    params(("project_id" = String, Path, description = "Project id")),
    responses(
        (status = 204, description = "The project is deleted and purged"),
        (status = 202, description = "Delete accepted; the purge still runs in the background")
    ),
    security(("grant" = []))
)]
async fn delete_project_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Result<Response, ApiError> {
    match delete_project(&state, &access, &project_id).await? {
        crate::service::apps::Deletion::Done => Ok(StatusCode::NO_CONTENT.into_response()),
        crate::service::apps::Deletion::InProgress => Ok((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "deleting": true })),
        )
            .into_response()),
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/deployments/{deployment_id}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("deployment_id" = String, Path, description = "Target deployment attempt id, or a v1 production deploy id")
    ),
    responses((status = 200, description = "The deployment (attempt, or v1 row served as one)", body = TargetAttempt)),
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
    path = "/api/v1/projects/{project_id}/deployments/{deployment_id}/log",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("deployment_id" = String, Path, description = "Target deployment attempt id, or a v1 production deploy id")
    ),
    responses((status = 200, description = "The deployment's outcome line", body = DeploymentLog)),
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
    path = "/api/v1/projects/{project_id}/deployments/{deployment_id}/cancel",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("deployment_id" = String, Path, description = "Target deployment attempt id")
    ),
    responses(
        (status = 200, description = "The updated deployment attempt", body = TargetAttempt),
        (status = 404, description = "Deployment not found"),
        (status = 409, description = "Deployment is terminal or past the point of no return")
    ),
    security(("grant" = []))
)]
async fn cancel_deployment_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, deployment_id)): Path<(String, String)>,
) -> Result<Json<TargetAttempt>, ApiError> {
    cancel_deployment(&state, &access, &project_id, &deployment_id)
        .await
        .map(Json)
}

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/deployments",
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
    path = "/api/v1/projects/{project_id}/rollback",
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
    path = "/api/v1/projects/{project_id}/sync-status",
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
    use crate::models::{new_id, DeployIntent, DeployStatus};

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
            label: None,
        };
        assert_eq!(defaulted.effective_limit(), 50);
        assert_eq!(defaulted.effective_cursor(), None);
        let clamped = PageRequest {
            cursor: Some(String::new()),
            limit: Some(500),
            label: None,
        };
        assert_eq!(clamped.effective_limit(), 100);
        assert_eq!(clamped.effective_cursor(), None);
        let floored = PageRequest {
            cursor: Some("b".into()),
            limit: Some(0),
            label: None,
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
                url: String::new(),
                domains: Vec::new(),
                git_url: None,
                source_mode: "unlinked".into(),
                last_deployment: None,
                created_at: String::new(),
                updated_at: String::new(),
                last_request_at: None,
                labels: BTreeMap::new(),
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
                label: None,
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
                label: None,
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
                label: None,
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
                label: None,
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
        let value =
            serde_json::to_value(project_from_row(&row, BTreeMap::new())).expect("serializes");
        for present in [
            "id",
            "slug",
            "name",
            "status",
            "desiredState",
            "servingSha",
            "sourceMode",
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
        let parked_value =
            serde_json::to_value(project_from_row(&parked, BTreeMap::new())).expect("serializes");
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
                deploy_id: None,
                activated_config_fingerprint: None,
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

    /// `sourceMode` follows the persisted Void marker, import source and
    /// attempt intents; `gitUrl` follows the install's public Git origin and
    /// is absent when Git HTTP is not publicly reachable.
    #[tokio::test]
    async fn project_source_mode_and_git_url_follow_metadata_and_install_publicness() {
        use crate::deployment_target::{advance_desired, ensure_production_target, TargetIntent};
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let access = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        let blank = seed_app(pool, "blank", 30064).await;
        let imported = seed_app(pool, "imported", 30066).await;
        db::set_app_import_source(pool, &imported.id, Some(r#"{"kind":"blank"}"#))
            .await
            .expect("import source");
        let void_marked = seed_app(pool, "voidmarked", 30068).await;
        sqlx::query("INSERT INTO void_project (app_id, created_at) VALUES (?, ?)")
            .bind(&void_marked.id)
            .bind(crate::models::now_iso())
            .execute(pool)
            .await
            .expect("void marker");
        let upload_deploy = seed_app(pool, "uploaddeploy", 30070).await;
        let target = ensure_production_target(pool, &upload_deploy.id)
            .await
            .expect("upload target");
        advance_desired(pool, &target.id, SHA_A, TargetIntent::Upload)
            .await
            .expect("upload attempt");
        let git_deploy = seed_app(pool, "gitdeploy", 30072).await;
        let target = ensure_production_target(pool, &git_deploy.id)
            .await
            .expect("git target");
        advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
            .await
            .expect("git attempt");
        for (app, mode) in [
            (&blank, "unlinked"),
            (&imported, "git"),
            (&void_marked, "void"),
            (&upload_deploy, "void"),
            (&git_deploy, "git"),
        ] {
            let project = get_project(&harness.state, &access, &app.id)
                .await
                .expect("project reads");
            assert_eq!(project.source_mode, mode, "slug {}", project.slug);
            assert_eq!(
                project.git_url,
                Some(format!("http://git.localhost:9080/{}", project.slug)),
                "dev public Git origin on {}",
                project.slug
            );
        }
        let cloud = Harness::with_config(|cfg| cfg.tenancy = crate::config::Tenancy::Cloud).await;
        let cloud_access =
            grant_access(&cloud.state.pool, &[Scope::ProjectRead], Resource::Instance).await;
        let app = seed_app(&cloud.state.pool, "cloudapp", 30074).await;
        let project = get_project(&cloud.state, &cloud_access, &app.id)
            .await
            .expect("cloud project reads");
        assert_eq!(project.source_mode, "unlinked");
        assert_eq!(
            project.git_url,
            Some(format!("http://git.localhost:9080/{}", project.slug)),
            "cloud platform exposes Git HTTP on its public origin"
        );
        cloud.finish().await;
        harness.finish().await;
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
            queued
                .target_id
                .as_deref()
                .expect("trigger names its target"),
            &queued.id,
            queued.generation,
            TargetDeployStatus::Building,
            None,
        )
        .await
        .expect("building");
        transition(
            pool,
            queued
                .target_id
                .as_deref()
                .expect("trigger names its target"),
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

    /// A v1 production deploy id serves the v1 row through the attempt shape
    /// (its own id, `DeployStatus` vocabulary, stored build log): a client
    /// polling the id the push pipeline handed back keeps reading `success`.
    /// An attempt id keeps reading the attempt itself (trigger ids
    /// round-trip): a queued attempt reads empty even when an older same-SHA
    /// row holds a log, and a v1 row reports the attempt that actually drove
    /// it — never a later same-SHA attempt's coordinates.
    #[tokio::test]
    async fn v1_deploy_ids_serve_the_v1_row() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        crate::deployment_target::store::apply_schema(pool)
            .await
            .expect("targets schema");
        let app = seed_app(pool, "v1compat", 30120).await;
        let other = seed_app(pool, "v1sibling", 30122).await;
        let reader = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        // The push pipeline's v1 row: success with a stored build log.
        let v1 = db::upsert_deploy(
            pool,
            None,
            &app.id,
            None,
            DeployStatus::Success,
            Some(SHA_A),
            "▸ build ok\nall good\n",
        )
        .await
        .expect("seed v1 row");
        // Status serves the row itself: its own id, the deploy vocabulary.
        let status = deployment_status(&harness.state, &reader, &app.id, &v1.id)
            .await
            .expect("v1 status reads");
        assert_eq!(status.id, v1.id);
        assert_eq!(status.project_id, app.id);
        assert_eq!(status.source_ref, "production");
        assert_eq!(status.sha, SHA_A);
        assert_eq!(status.status, "success");
        // Without a fenced attempt the coordinates fall back to the
        // production target (here: none yet) and generation zero.
        assert_eq!(status.generation, 0);
        // Log serves the stored build log, not just the close reason.
        let log = deployment_log(&harness.state, &reader, &app.id, &v1.id)
            .await
            .expect("v1 log reads");
        assert_eq!(log.project_id, app.id);
        assert_eq!(log.deployment_id, v1.id);
        assert_eq!(log.status, "success");
        assert!(log.log.contains("all good"), "got {:?}", log.log);
        // The sibling project cannot observe it: no cross-project oracle.
        let cross = deployment_status(&harness.state, &reader, &other.id, &v1.id).await;
        assert!(matches!(cross, Err(ApiError::NotFound(_))));
        let cross_log = deployment_log(&harness.state, &reader, &other.id, &v1.id).await;
        assert!(matches!(cross_log, Err(ApiError::NotFound(_))));
        // Scope runs before existence: a grant that cannot read the project
        // gets 403 even for a real v1 id.
        let scoped = grant_access(
            pool,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: other.id.clone(),
            },
        )
        .await;
        let denied = deployment_status(&harness.state, &scoped, &app.id, &v1.id).await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        let denied_log = deployment_log(&harness.state, &scoped, &app.id, &v1.id).await;
        assert!(matches!(denied_log, Err(ApiError::Forbidden(_))));
        // A trigger's attempt id round-trips with the attempt vocabulary.
        // While queued it reads empty: the older same-SHA row's log never
        // leaks into a run that has not started.
        let deployer = deploy_access(pool).await;
        let queued = trigger_deployment(&harness.state, &deployer, &app.id, trigger_body(SHA_A))
            .await
            .expect("trigger");
        let back = deployment_status(&harness.state, &reader, &app.id, &queued.id)
            .await
            .expect("attempt reads");
        assert_eq!(back.id, queued.id);
        assert_eq!(back.status, "queued");
        let mapped = deployment_log(&harness.state, &reader, &app.id, &queued.id)
            .await
            .expect("mapped log reads");
        assert_eq!(mapped.deployment_id, queued.id);
        assert_eq!(mapped.status, "queued");
        assert!(mapped.log.is_empty(), "got {:?}", mapped.log);
        // The v1 row borrows no coordinates: no attempt drove it, so it
        // reports the production target at generation zero — not the queued
        // same-SHA attempt's generation.
        let pointed = deployment_status(&harness.state, &reader, &app.id, &v1.id)
            .await
            .expect("v1 status again");
        assert_eq!(pointed.target_id, queued.target_id);
        assert_eq!(pointed.generation, 0);
        assert_ne!(pointed.generation, queued.generation);
    }

    /// A failed attempt never borrows an older same-SHA success row's log:
    /// the close reason wins, even when the earlier run left `all good`.
    #[tokio::test]
    async fn failed_attempt_keeps_its_reason_next_to_older_success() {
        use crate::deployment_target::{transition, TargetDeployStatus};
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        crate::deployment_target::store::apply_schema(pool)
            .await
            .expect("targets schema");
        let app = seed_app(pool, "failedlog", 30128).await;
        let reader = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        // The earlier run's v1 row: success with a stored build log.
        let v1 = db::upsert_deploy(
            pool,
            None,
            &app.id,
            None,
            DeployStatus::Success,
            Some(SHA_A),
            "▸ build ok\nall good\n",
        )
        .await
        .expect("seed v1 row");
        // A redeploy of the same SHA fails before linking any row.
        let deployer = deploy_access(pool).await;
        let queued = trigger_deployment(&harness.state, &deployer, &app.id, trigger_body(SHA_A))
            .await
            .expect("trigger");
        transition(
            pool,
            queued
                .target_id
                .as_deref()
                .expect("trigger names its target"),
            &queued.id,
            queued.generation,
            TargetDeployStatus::Building,
            None,
        )
        .await
        .expect("building");
        transition(
            pool,
            queued
                .target_id
                .as_deref()
                .expect("trigger names its target"),
            &queued.id,
            queued.generation,
            TargetDeployStatus::Failed,
            Some("build boom"),
        )
        .await
        .expect("failed");
        let log = deployment_log(&harness.state, &reader, &app.id, &queued.id)
            .await
            .expect("failed log reads");
        assert_eq!(log.status, "failed");
        assert!(log.log.contains("build boom"), "got {:?}", log.log);
        assert!(!log.log.contains("all good"), "got {:?}", log.log);
        // The older row still serves its own log under its own id.
        let own = deployment_log(&harness.state, &reader, &app.id, &v1.id)
            .await
            .expect("v1 log reads");
        assert!(own.log.contains("all good"), "got {:?}", own.log);
    }

    /// A preview attempt serves its own environment's row, never the
    /// production same-SHA row: queued reads empty, past-queued reads the
    /// linked environment row, and a failure carries the close reason.
    #[tokio::test]
    async fn preview_attempt_serves_its_own_environment_row() {
        use crate::deployment_target::{
            advance_desired, ensure_preview_target, record_attempt_deploy_id, transition,
            AdvanceOutcome, TargetDeployStatus, TargetIntent,
        };
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        crate::deployment_target::store::apply_schema(pool)
            .await
            .expect("targets schema");
        let app = seed_app(pool, "previewlog", 30130).await;
        let reader = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        // A production success for this SHA must never leak into the preview.
        db::upsert_deploy(
            pool,
            None,
            &app.id,
            None,
            DeployStatus::Success,
            Some(SHA_A),
            "▸ build ok\nproduction log\n",
        )
        .await
        .expect("seed production row");
        let env = db::create_environment(
            pool,
            &crate::config::config_for_tests(),
            db::NewEnvironment {
                app_id: &app.id,
                slug: &app.slug,
                label: "feat",
                kind: crate::models::EnvironmentKind::Branch,
                git_ref: "refs/heads/feat",
                created_by: "test",
                listen: 30132,
                internal: 30133,
            },
        )
        .await
        .expect("seed preview environment");
        let target = ensure_preview_target(pool, &app.id, "refs/heads/feat")
            .await
            .expect("preview target");
        let (generation, attempt_id) =
            match advance_desired(pool, &target.id, SHA_A, TargetIntent::Deploy)
                .await
                .expect("advance preview")
            {
                AdvanceOutcome::Advanced {
                    generation,
                    deployment_id,
                } => (generation, deployment_id),
                other => panic!("must allocate, got {other:?}"),
            };
        // Queued: no production text, even for a SHA production built.
        let queued = deployment_log(&harness.state, &reader, &app.id, &attempt_id)
            .await
            .expect("queued preview log reads");
        assert!(queued.log.is_empty(), "got {:?}", queued.log);
        // Past queued with its own linked environment row: the preview's log.
        let own = db::upsert_deploy(
            pool,
            None,
            &app.id,
            Some(&env.id),
            DeployStatus::Building,
            Some(SHA_A),
            "preview log\n",
        )
        .await
        .expect("seed preview row");
        record_attempt_deploy_id(pool, &target.id, &attempt_id, generation, &own.id)
            .await
            .expect("link preview row");
        transition(
            pool,
            &target.id,
            &attempt_id,
            generation,
            TargetDeployStatus::Building,
            None,
        )
        .await
        .expect("building");
        let log = deployment_log(&harness.state, &reader, &app.id, &attempt_id)
            .await
            .expect("preview log reads");
        assert!(log.log.contains("preview log"), "got {:?}", log.log);
        assert!(!log.log.contains("production log"), "got {:?}", log.log);
        // Failed: the close reason wins, appended to the preview's own log.
        transition(
            pool,
            &target.id,
            &attempt_id,
            generation,
            TargetDeployStatus::Failed,
            Some("preview boom"),
        )
        .await
        .expect("failed");
        let failed = deployment_log(&harness.state, &reader, &app.id, &attempt_id)
            .await
            .expect("failed preview log reads");
        assert_eq!(failed.status, "failed");
        assert!(failed.log.contains("preview boom"), "got {:?}", failed.log);
        assert!(failed.log.contains("preview log"), "got {:?}", failed.log);
        assert!(
            !failed.log.contains("production log"),
            "got {:?}",
            failed.log
        );
    }

    /// A v1 row reports the attempt that actually drove it: linking the
    /// first attempt pins its coordinates, and a later same-SHA attempt
    /// never moves them.
    #[tokio::test]
    async fn v1_row_reports_its_driver_not_a_later_attempt() {
        use crate::deployment_target::{record_attempt_deploy_id, transition, TargetDeployStatus};
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        crate::deployment_target::store::apply_schema(pool)
            .await
            .expect("targets schema");
        let app = seed_app(pool, "v1driver", 30134).await;
        let reader = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        let v1 = db::upsert_deploy(
            pool,
            None,
            &app.id,
            None,
            DeployStatus::Success,
            Some(SHA_A),
            "▸ build ok\nall good\n",
        )
        .await
        .expect("seed v1 row");
        let deployer = deploy_access(pool).await;
        let first = trigger_deployment(&harness.state, &deployer, &app.id, trigger_body(SHA_A))
            .await
            .expect("first trigger");
        // Undriven: generation zero, no borrowed coordinates.
        let unlinked = deployment_status(&harness.state, &reader, &app.id, &v1.id)
            .await
            .expect("v1 status reads");
        assert_eq!(unlinked.generation, 0);
        // The driver links the row it wrote: the v1 row now names it.
        record_attempt_deploy_id(
            pool,
            first
                .target_id
                .as_deref()
                .expect("trigger names its target"),
            &first.id,
            first.generation,
            &v1.id,
        )
        .await
        .expect("link driver row");
        let pointed = deployment_status(&harness.state, &reader, &app.id, &v1.id)
            .await
            .expect("v1 status again");
        assert_eq!(pointed.target_id, first.target_id);
        assert_eq!(pointed.generation, first.generation);
        // A later same-SHA attempt (the first failed without driving)
        // never moves the row's coordinates.
        transition(
            pool,
            first
                .target_id
                .as_deref()
                .expect("trigger names its target"),
            &first.id,
            first.generation,
            TargetDeployStatus::Building,
            None,
        )
        .await
        .expect("building");
        transition(
            pool,
            first
                .target_id
                .as_deref()
                .expect("trigger names its target"),
            &first.id,
            first.generation,
            TargetDeployStatus::Failed,
            Some("first boom"),
        )
        .await
        .expect("failed");
        let second = trigger_deployment(&harness.state, &deployer, &app.id, trigger_body(SHA_A))
            .await
            .expect("second trigger");
        assert_ne!(second.id, first.id);
        let steady = deployment_status(&harness.state, &reader, &app.id, &v1.id)
            .await
            .expect("v1 status steady");
        assert_eq!(steady.target_id, first.target_id);
        assert_eq!(steady.generation, first.generation);
    }

    /// A v1 row whose SHA has not arrived yet still serves its own status
    /// instead of 404: the client polling the handed-back id keeps reading
    /// until the SHA lands.
    #[tokio::test]
    async fn v1_row_without_sha_serves_its_status() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        crate::deployment_target::store::apply_schema(pool)
            .await
            .expect("targets schema");
        let app = seed_app(pool, "v1nosha", 30136).await;
        let reader = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        let v1 = db::upsert_deploy(
            pool,
            None,
            &app.id,
            None,
            DeployStatus::Queued,
            None,
            "▸ queued\n",
        )
        .await
        .expect("seed sha-less row");
        let status = deployment_status(&harness.state, &reader, &app.id, &v1.id)
            .await
            .expect("sha-less status reads");
        assert_eq!(status.id, v1.id);
        assert_eq!(status.sha, "");
        assert_eq!(status.status, "queued");
        assert_eq!(status.generation, 0);
        let log = deployment_log(&harness.state, &reader, &app.id, &v1.id)
            .await
            .expect("sha-less log reads");
        assert!(log.log.contains("queued"), "got {:?}", log.log);
    }

    /// A v1 row with no production target at all names no target: no
    /// attempt ever drove it and none was ever fenced, so the fabricated
    /// project id is gone and the field is absent on the wire.
    #[tokio::test]
    async fn v1_row_without_target_names_no_target() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        crate::deployment_target::store::apply_schema(pool)
            .await
            .expect("targets schema");
        let app = seed_app(pool, "v1notarget", 30138).await;
        let reader = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        let v1 = db::upsert_deploy(
            pool,
            None,
            &app.id,
            None,
            DeployStatus::Building,
            Some(SHA_A),
            "▸ build: bun run build\n",
        )
        .await
        .expect("seed v1 row");
        let status = deployment_status(&harness.state, &reader, &app.id, &v1.id)
            .await
            .expect("v1 status reads");
        assert_eq!(status.target_id, None);
        assert_eq!(status.generation, 0);
        let value = serde_json::to_value(&status).expect("attempt serializes");
        assert!(
            value.get("targetId").is_none(),
            "absent target id stays off the wire, got {value}"
        );
    }

    /// A failed attempt serves its closed linked row unchanged: the stored
    /// text below is exactly what `Progress::fail` writes for step
    /// `"build"` and error `"build boom"` (`ERROR: {summary}\n{detail}`
    /// with summary `"build failed: build boom"`), while the attempt's own
    /// close reason is `ERROR: build boom` — appending it would double the
    /// error line.
    #[tokio::test]
    async fn failed_attempt_with_linked_error_line_reads_once() {
        use crate::deployment_target::{record_attempt_deploy_id, transition, TargetDeployStatus};
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        crate::deployment_target::store::apply_schema(pool)
            .await
            .expect("targets schema");
        let app = seed_app(pool, "failonce", 30140).await;
        let reader = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        let deployer = deploy_access(pool).await;
        let queued = trigger_deployment(&harness.state, &deployer, &app.id, trigger_body(SHA_A))
            .await
            .expect("trigger");
        let target = queued.target_id.clone().expect("trigger names its target");
        transition(
            pool,
            &target,
            &queued.id,
            queued.generation,
            TargetDeployStatus::Building,
            None,
        )
        .await
        .expect("building");
        transition(
            pool,
            &target,
            &queued.id,
            queued.generation,
            TargetDeployStatus::Failed,
            Some("build boom"),
        )
        .await
        .expect("failed");
        // Exactly `Progress::fail`'s output for this step and error: the
        // row is closed as `Failed`, and its last line is the detail, not
        // the attempt's close reason.
        let stored = "▸ build: bun run build\nERROR: build failed: build boom\nbuild boom\n";
        let v1 = db::upsert_deploy(
            pool,
            None,
            &app.id,
            None,
            DeployStatus::Failed,
            Some(SHA_A),
            stored,
        )
        .await
        .expect("seed linked v1 row");
        record_attempt_deploy_id(pool, &target, &queued.id, queued.generation, &v1.id)
            .await
            .expect("link driver row");
        let log = deployment_log(&harness.state, &reader, &app.id, &queued.id)
            .await
            .expect("failed log reads");
        assert_eq!(log.log, stored, "got {:?}", log.log);
    }

    /// Preview v1 rows never widen into the deployment surface, and
    /// unknown ids stay 404 on both reads.
    #[tokio::test]
    async fn deployment_reads_reject_preview_and_unknown_v1() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        crate::deployment_target::store::apply_schema(pool)
            .await
            .expect("targets schema");
        let app = seed_app(pool, "v1preview", 30124).await;
        let reader = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        let env = db::create_environment(
            pool,
            &crate::config::config_for_tests(),
            db::NewEnvironment {
                app_id: &app.id,
                slug: &app.slug,
                label: "feat",
                kind: crate::models::EnvironmentKind::Branch,
                git_ref: "refs/heads/feat",
                created_by: "test",
                listen: 30126,
                internal: 30127,
            },
        )
        .await
        .expect("seed preview environment");
        let preview = db::queue_deploy(
            pool,
            &app.id,
            Some(&env.id),
            DeployIntent::Redeploy,
            SHA_B,
            None,
        )
        .await
        .expect("seed preview row");
        let status = deployment_status(&harness.state, &reader, &app.id, &preview).await;
        assert!(matches!(status, Err(ApiError::NotFound(_))));
        let log = deployment_log(&harness.state, &reader, &app.id, &preview).await;
        assert!(matches!(log, Err(ApiError::NotFound(_))));
        let missing = deployment_status(&harness.state, &reader, &app.id, "no-such-deploy").await;
        assert!(matches!(missing, Err(ApiError::NotFound(_))));
        let missing_log = deployment_log(&harness.state, &reader, &app.id, "no-such-deploy").await;
        assert!(matches!(missing_log, Err(ApiError::NotFound(_))));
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
        assert!(
            try_activate(pool, &target.id, &deployment_id, generation, None)
                .await
                .expect("activate")
                .is_applied()
        );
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

    /// Bearer-carrying HTTP helper: the service plane's acceptance contract
    /// is the router's answer (status), not the handler's error value.
    async fn http(
        h: &Harness,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        use tower::ServiceExt as _;
        let mut builder = axum::http::Request::builder().method(method).uri(path);
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let body = match body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                axum::body::Body::from(value.to_string())
            }
            None => axum::body::Body::empty(),
        };
        let res = h
            .router
            .clone()
            .oneshot(builder.body(body).expect("request"))
            .await
            .expect("router call");
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body");
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        (status, value)
    }

    /// A live service bearer over HTTP: the full closed scope set.
    async fn service_bearer(pool: &sqlx::SqlitePool) -> String {
        let principal = new_id();
        authority::create_principal(pool, &principal, "service", "test")
            .await
            .expect("seed service principal");
        let (_, bearer) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: Scope::SERVICE_INSTANCE_SCOPES.to_vec(),
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint service grant");
        bearer
    }

    /// A linked human operator's `instance:admin` bearer (minted through
    /// the same grant/principal path OAuth issues for a Noite ID operator).
    async fn human_admin_bearer(pool: &sqlx::SqlitePool) -> String {
        let principal = new_id();
        authority::create_principal(pool, &principal, "operator", "test admin")
            .await
            .expect("seed operator principal");
        authority::operator::link_test_identity(pool, &principal).await;
        let (_, bearer) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "console".into(),
                scopes: vec![Scope::InstanceAdmin],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint instance admin grant");
        bearer
    }

    /// A cloud instance admin can list every project, including ones created
    /// with opaque Outer ownership labels.
    #[tokio::test]
    async fn cloud_instance_admin_lists_all_projects_with_outer_labels() {
        let harness = Harness::with_config(|cfg| {
            cfg.tenancy = crate::config::Tenancy::Cloud;
        })
        .await;
        let pool = &harness.state.pool;
        let first = seed_app(pool, "outer-one", 30200).await;
        let second = seed_app(pool, "outer-two", 30202).await;
        let mut labels = std::collections::BTreeMap::new();
        labels.insert("outer.owner".to_string(), "user-1".to_string());
        labels.insert("outer.app".to_string(), "app-1".to_string());
        project_labels::replace_labels(pool, &first.id, &labels)
            .await
            .expect("seed outer labels");
        let admin = human_admin_bearer(pool).await;
        let (status, page) = http(
            &harness,
            "GET",
            "/api/v1/projects?limit=100",
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let projects = page
            .get("projects")
            .and_then(|v| v.as_array())
            .expect("projects array");
        let slugs: Vec<&str> = projects
            .iter()
            .filter_map(|p| p.get("slug").and_then(|s| s.as_str()))
            .collect();
        assert!(slugs.contains(&first.slug.as_str()), "{slugs:?}");
        assert!(slugs.contains(&second.slug.as_str()), "{slugs:?}");
        let listed = projects
            .iter()
            .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(first.id.as_str()))
            .expect("outer-labeled project listed");
        assert_eq!(
            listed
                .get("labels")
                .and_then(|v| v.get("outer.owner"))
                .and_then(|v| v.as_str()),
            Some("user-1")
        );
        assert_eq!(
            listed
                .get("labels")
                .and_then(|v| v.get("outer.app"))
                .and_then(|v| v.as_str()),
            Some("app-1")
        );
        harness.finish().await;
    }

    /// The whole project lifecycle over HTTP: create (201), idempotent
    /// retry (200, same project), label filter, patch, invalid labels
    /// (400), delete, and the purge (GET reads 404 afterwards).
    #[tokio::test]
    async fn service_project_lifecycle_over_http() {
        let harness = Harness::new().await;
        let service = service_bearer(&harness.state.pool).await;
        let create = serde_json::json!({
            "slug": "svc-http",
            "name": "HTTP Service",
            "labels": {"outer.owner": "user-1"},
            "idempotencyKey": "lifecycle-1",
        });
        let (status, body) = http(
            &harness,
            "POST",
            "/api/v1/projects",
            Some(&service),
            Some(create.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let id = body
            .get("id")
            .and_then(|v| v.as_str())
            .expect("project id")
            .to_string();
        assert_eq!(
            body.get("labels")
                .and_then(|v| v.get("outer.owner"))
                .and_then(|v| v.as_str()),
            Some("user-1")
        );
        // A retry with the same key returns the first call's project.
        let (status, again) = http(
            &harness,
            "POST",
            "/api/v1/projects",
            Some(&service),
            Some(create),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(again.get("id").and_then(|v| v.as_str()), Some(id.as_str()));
        // A create without the key is refused, not defaulted (the JSON
        // extractor rejects the missing field as 422).
        let (status, _) = http(
            &harness,
            "POST",
            "/api/v1/projects",
            Some(&service),
            Some(serde_json::json!({"slug": "no-key", "name": "No Key"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        // The label filter finds it; a value it does not carry finds nothing.
        let (status, page) = http(
            &harness,
            "GET",
            "/api/v1/projects?label=outer.owner=user-1",
            Some(&service),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let slugs: Vec<&str> = page
            .get("projects")
            .and_then(|v| v.as_array())
            .map(|projects| {
                projects
                    .iter()
                    .filter_map(|p| p.get("slug").and_then(|s| s.as_str()))
                    .collect()
            })
            .unwrap_or_default();
        assert!(slugs.contains(&"svc-http"), "filter finds it: {slugs:?}");
        let (status, page) = http(
            &harness,
            "GET",
            "/api/v1/projects?label=outer.owner=user-2",
            Some(&service),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            page.get("projects")
                .and_then(|v| v.as_array())
                .map(|v| v.len()),
            Some(0)
        );
        // Merge and unset through PATCH; an invalid key is a 400.
        let (status, patched) = http(
            &harness,
            "PATCH",
            &format!("/api/v1/projects/{id}/labels"),
            Some(&service),
            Some(serde_json::json!({"set": {"tier": "hot"}, "unset": ["outer.owner"]})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            patched.get("labels"),
            Some(&serde_json::json!({"tier": "hot"}))
        );
        let (status, _) = http(
            &harness,
            "PATCH",
            &format!("/api/v1/projects/{id}/labels"),
            Some(&service),
            Some(serde_json::json!({"set": {"BAD KEY!": "x"}})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // Delete, then the purge: the row no longer reads.
        let (status, _) = http(
            &harness,
            "DELETE",
            &format!("/api/v1/projects/{id}"),
            Some(&service),
            None,
        )
        .await;
        assert!(
            status == StatusCode::NO_CONTENT || status == StatusCode::ACCEPTED,
            "delete, got {status}"
        );
        let mut gone = false;
        // The purge of a fresh project is synchronous (`204`); an accepted
        // background wipe (`202`) lands without any clock wait — yield to
        // the runtime instead of sleeping.
        for _ in 0..1000 {
            let (status, _) = http(
                &harness,
                "GET",
                &format!("/api/v1/projects/{id}"),
                Some(&service),
                None,
            )
            .await;
            if status == StatusCode::NOT_FOUND {
                gone = true;
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(gone, "deleted project purges");
        harness.finish().await;
    }

    /// G-activity contract (adapter map §5): `lastRequestAt` rides the
    /// project read and the list, with minute resolution from the edge's
    /// exact per-minute buckets, and stays absent for projects the edge
    /// never counted. A regressed read path that drops the attach (or a
    /// bucket format the max query no longer orders) fails here.
    #[tokio::test]
    async fn project_reads_carry_last_request_at_over_http() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let service = service_bearer(pool).await;
        let create = |slug: &str, key: &str| {
            serde_json::json!({
                "slug": slug, "name": slug,
                "labels": {}, "idempotencyKey": key,
            })
        };
        let (status, body) = http(
            &harness,
            "POST",
            "/api/v1/projects",
            Some(&service),
            Some(create("req-active", "req-1")),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let id = body
            .get("id")
            .and_then(|v| v.as_str())
            .expect("created project has an id")
            .to_string();
        let (status, _) = http(
            &harness,
            "POST",
            "/api/v1/projects",
            Some(&service),
            Some(create("req-quiet", "req-2")),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        // Two buckets; the read must report the later minute.
        crate::db::record_edge_minutes(
            pool,
            &id,
            &[
                ("2026-12-01T10:00Z".to_string(), 5),
                ("2026-12-01T10:03Z".to_string(), 7),
            ],
        )
        .await
        .expect("seed edge minutes");
        let (status, one) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{id}"),
            Some(&service),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            one.get("lastRequestAt"),
            Some(&serde_json::json!("2026-12-01T10:03Z")),
            "read reports the latest counted minute: {one}"
        );
        // The list carries the same minute for the counted project and no
        // key at all for the quiet one.
        let (status, filtered) =
            http(&harness, "GET", "/api/v1/projects", Some(&service), None).await;
        assert_eq!(status, StatusCode::OK);
        let projects = filtered
            .get("projects")
            .and_then(|v| v.as_array())
            .expect("project list");
        let active = projects
            .iter()
            .find(|p| p.get("slug").and_then(|s| s.as_str()) == Some("req-active"))
            .expect("active project listed");
        assert_eq!(
            active.get("lastRequestAt"),
            Some(&serde_json::json!("2026-12-01T10:03Z")),
            "list reports the latest counted minute: {active}"
        );
        let quiet = projects
            .iter()
            .find(|p| p.get("slug").and_then(|s| s.as_str()) == Some("req-quiet"))
            .expect("quiet project listed");
        assert!(
            quiet.get("lastRequestAt").is_none(),
            "uncounted project omits the key: {quiet}"
        );
        harness.finish().await;
    }

    /// Every service-plane mutation refuses without `instance:projects`:
    /// a project grant (even for its own project), a service grant with a
    /// narrower scope, and no bearer at all.
    #[tokio::test]
    async fn service_plane_refuses_without_its_scope_over_http() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let seed = seed_app(pool, "scoped-victim", 30200).await;
        let service = service_bearer(pool).await;
        // A project-scoped grant manages nothing, not even its own project.
        let member_bearer = {
            let principal = new_id();
            authority::create_principal(pool, &principal, "service", "test")
                .await
                .expect("seed member principal");
            let (_, bearer) = grants::create_grant(
                pool,
                &NewGrant {
                    principal_id: principal,
                    label: "test".into(),
                    scopes: vec![Scope::ProjectRead],
                    resource: Resource::Project {
                        project_id: seed.id.clone(),
                    },
                    expires_at: None,
                },
            )
            .await
            .expect("mint member grant");
            bearer
        };
        // A service grant carrying only the audit scope cannot manage.
        let narrow_principal = new_id();
        authority::create_principal(pool, &narrow_principal, "service", "test")
            .await
            .expect("seed narrow principal");
        let (_, narrow) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: narrow_principal,
                label: "test".into(),
                scopes: vec![Scope::InstanceAudit],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint narrow grant");
        let create = Some(serde_json::json!({
            "slug": "refused", "name": "Refused",
            "labels": {}, "idempotencyKey": "refuse-1",
        }));
        for bearer in [Some(member_bearer.as_str()), Some(narrow.as_str()), None] {
            let (status, _) =
                http(&harness, "POST", "/api/v1/projects", bearer, create.clone()).await;
            assert_eq!(
                status,
                if bearer.is_none() {
                    StatusCode::UNAUTHORIZED
                } else {
                    StatusCode::FORBIDDEN
                }
            );
            let (status, _) = http(
                &harness,
                "PATCH",
                &format!("/api/v1/projects/{}/labels", seed.id),
                bearer,
                Some(serde_json::json!({"set": {"a": "b"}})),
            )
            .await;
            assert_eq!(
                status,
                if bearer.is_none() {
                    StatusCode::UNAUTHORIZED
                } else {
                    StatusCode::FORBIDDEN
                }
            );
            let (status, _) = http(
                &harness,
                "DELETE",
                &format!("/api/v1/projects/{}", seed.id),
                bearer,
                None,
            )
            .await;
            assert_eq!(
                status,
                if bearer.is_none() {
                    StatusCode::UNAUTHORIZED
                } else {
                    StatusCode::FORBIDDEN
                }
            );
            // Scope before existence: a missing project reads the same.
            let (status, _) = http(
                &harness,
                "GET",
                "/api/v1/projects/no-such-project",
                bearer,
                None,
            )
            .await;
            assert_eq!(
                status,
                if bearer.is_none() {
                    StatusCode::UNAUTHORIZED
                } else {
                    StatusCode::FORBIDDEN
                }
            );
        }
        // The full service grant still manages: the seed survives the refusals.
        let (status, _) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{}", seed.id),
            Some(&service),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        harness.finish().await;
    }

    /// The probe: a project-scoped grant carrying `instance:projects` on
    /// its own project still manages nothing. The row is written with raw
    /// SQL (every checked writer refuses the pairing); the router must
    /// answer 403 for labels, create, and delete alike.
    #[tokio::test]
    async fn project_grant_carrying_instance_projects_manages_nothing_over_http() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let seed = seed_app(pool, "rogue-scope", 30201).await;
        let principal = new_id();
        authority::create_principal(pool, &principal, "operator", "rogue")
            .await
            .expect("seed rogue principal");
        let bearer = authority::mint_bearer();
        sqlx::query(
            "INSERT INTO grant (id, principal_id, label, token_digest, scopes, resource_type, \
             project_id, target_id, expires_at, revoked_at, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, ?)",
        )
        .bind(new_id())
        .bind(&principal)
        .bind("rogue")
        .bind(authority::bearer_digest(&bearer))
        .bind(r#"["instance:projects"]"#)
        .bind("project")
        .bind(&seed.id)
        .bind(crate::models::now_iso())
        .execute(pool)
        .await
        .expect("rogue grant row");
        // Its own project labels: refused.
        let (status, _) = http(
            &harness,
            "PATCH",
            &format!("/api/v1/projects/{}/labels", seed.id),
            Some(&bearer),
            Some(serde_json::json!({"set": {"a": "b"}})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Creating: refused.
        let (status, _) = http(
            &harness,
            "POST",
            "/api/v1/projects",
            Some(&bearer),
            Some(serde_json::json!({
                "slug": "rogue-new", "name": "Rogue",
                "labels": {}, "idempotencyKey": "rogue-1",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Deleting its own project: refused.
        let (status, _) = http(
            &harness,
            "DELETE",
            &format!("/api/v1/projects/{}", seed.id),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        harness.finish().await;
    }

    /// Idempotency binds the key to one principal and one body: the same
    /// triple replays (200, same project), another principal or another
    /// body on the same key is a 409 carrying `idempotency_key_mismatch`.
    #[tokio::test]
    async fn project_create_idempotency_binds_principal_and_body_over_http() {
        use tower::ServiceExt as _;
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let first = service_bearer(pool).await;
        let second = service_bearer(pool).await;
        let create = |slug: &str, name: &str| {
            serde_json::json!({
                "slug": slug, "name": name,
                "labels": {"outer.owner": "user-1"},
                "idempotencyKey": "bound-key-1",
            })
        };
        // Raw-body POST: the 409 contract carries its code word in the
        // body, and the shared helper only keeps parsed JSON.
        async fn post_raw(
            h: &Harness,
            bearer: &str,
            body: serde_json::Value,
        ) -> (StatusCode, String) {
            let res = h
                .router
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/api/v1/projects")
                        .header("authorization", format!("Bearer {bearer}"))
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(body.to_string()))
                        .expect("request"),
                )
                .await
                .expect("router call");
            let status = res.status();
            let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
                .await
                .expect("body");
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
        let (status, created) = post_raw(&harness, &first, create("idem-a", "Idem A")).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = serde_json::from_str::<serde_json::Value>(&created)
            .expect("project json")
            .get("id")
            .and_then(|v| v.as_str())
            .expect("project id")
            .to_string();
        // Same key, same principal, same body: replay, same project.
        let (status, body) = post_raw(&harness, &first, create("idem-a", "Idem A")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body)
                .expect("project json")
                .get("id")
                .and_then(|v| v.as_str()),
            Some(id.as_str())
        );
        // Same key, same principal, different body: 409 with the code word.
        let (status, body) = post_raw(&harness, &first, create("idem-a", "Idem Renamed")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body)
                .expect("conflict json")
                .get("code")
                .and_then(|v| v.as_str()),
            Some("idempotency_key_mismatch"),
            "mismatch body carries the code word, got: {body}"
        );
        // Same key and body, different principal: 409 with the code word.
        let (status, body) = post_raw(&harness, &second, create("idem-a", "Idem A")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body)
                .expect("conflict json")
                .get("code")
                .and_then(|v| v.as_str()),
            Some("idempotency_key_mismatch"),
            "principal mismatch carries the code word, got: {body}"
        );
        // The first call's project is untouched by the refused reuses.
        let (status, _) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{id}"),
            Some(&first),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        harness.finish().await;
    }

    /// A live bearer over HTTP carrying exactly these instance scopes.
    async fn scope_bearer(pool: &sqlx::SqlitePool, scopes: &[Scope]) -> String {
        let principal = new_id();
        authority::create_principal(pool, &principal, "service", "test")
            .await
            .expect("seed service principal");
        let (_, bearer) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: scopes.to_vec(),
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        bearer
    }

    async fn created_project(
        harness: &Harness,
        bearer: &str,
        body: serde_json::Value,
    ) -> (StatusCode, String, serde_json::Value) {
        let (status, value) = http(
            harness,
            "POST",
            "/api/v1/projects",
            Some(bearer),
            Some(body),
        )
        .await;
        let id = value
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        (status, id, value)
    }

    /// A create with no policy needs only `instance:projects`: the project
    /// adopts the platform defaults, and the separate reads return them.
    #[tokio::test]
    async fn create_without_policy_keeps_defaults_over_http() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(pool, &[Scope::InstanceProjects, Scope::ProjectRead]).await;
        let (status, id, body) = created_project(
            &harness,
            &bearer,
            serde_json::json!({
                "slug": "policy-defaults",
                "name": "Defaults",
                "labels": {},
                "idempotencyKey": "defaults-1",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, limits) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{id}/limits"),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{limits}");
        assert_eq!(limits["indexPolicy"], "index", "{limits}");
        for field in [
            "clientRpm",
            "appRpm",
            "memoryMb",
            "cpuMaxPercent",
            "pidsMax",
            "sleepAfterS",
            "monthlyCap",
            "logRetentionDays",
            "backupsKeep",
        ] {
            assert!(
                limits[field].is_null(),
                "{field} is the platform default: {limits}"
            );
        }
        let (status, state) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{id}/state"),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(state["state"], "active");
        harness.finish().await;
    }

    /// An explicit initial policy is applied through the same services as
    /// the separate mutations, and both HTTP reads and the DB rows return
    /// exactly what the create asked for.
    #[tokio::test]
    async fn create_applies_initial_policy_and_reads_it_back_over_http() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(
            pool,
            &[
                Scope::InstanceProjects,
                Scope::InstanceLimits,
                Scope::InstanceState,
                Scope::ProjectRead,
            ],
        )
        .await;
        let (status, id, body) = created_project(
            &harness,
            &bearer,
            serde_json::json!({
                "slug": "policy-set",
                "name": "Policy Set",
                "labels": {"outer.owner": "user-1"},
                "limits": {
                    "clientRpm": 120,
                    "appRpm": 300,
                    "memoryMb": 256,
                    "cpuMaxPercent": 25,
                    "pidsMax": 1024,
                    "sleepAfterS": 900,
                    "monthlyCap": 5000,
                    "indexPolicy": "noindex",
                    "logRetentionDays": 14,
                    "backupsKeep": 3,
                },
                "state": "held",
                "idempotencyKey": "policy-set-1",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, limits) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{id}/limits"),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{limits}");
        assert_eq!(limits["clientRpm"], 120, "{limits}");
        assert_eq!(limits["appRpm"], 300, "{limits}");
        assert_eq!(limits["memoryMb"], 256, "{limits}");
        assert_eq!(limits["cpuMaxPercent"], 25, "{limits}");
        assert_eq!(limits["pidsMax"], 1024, "{limits}");
        assert_eq!(limits["sleepAfterS"], 900, "{limits}");
        assert_eq!(limits["monthlyCap"], 5000, "{limits}");
        assert_eq!(limits["indexPolicy"], "noindex", "{limits}");
        assert_eq!(limits["logRetentionDays"], 14, "{limits}");
        assert_eq!(limits["backupsKeep"], 3, "{limits}");
        let (status, state) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{id}/state"),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{state}");
        assert_eq!(state["state"], "held", "{state}");
        // The reads are the committed rows, not a projection of the body.
        assert_eq!(
            db::get_project_state(pool, &id).await.expect("state row"),
            "held"
        );
        let limit = db::get_app_limit(pool, &id).await.expect("limit row");
        assert_eq!(limit.client_rpm, Some(120));
        assert_eq!(limit.memory_mb, Some(256));
        assert_eq!(limit.cpu_max_percent, Some(25));
        assert_eq!(limit.pids_max, Some(1024));
        assert_eq!(limit.sleep_after_s, Some(900));
        // Explicit defaults are adopted exactly like an omitted policy.
        let (status, defaults_id, body) = created_project(
            &harness,
            &bearer,
            serde_json::json!({
                "slug": "policy-explicit-defaults",
                "name": "Explicit Defaults",
                "limits": {},
                "state": "active",
                "idempotencyKey": "policy-explicit-1",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, limits) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{defaults_id}/limits"),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{limits}");
        assert_eq!(limits["indexPolicy"], "index", "{limits}");
        assert!(limits["clientRpm"].is_null(), "{limits}");
        let (status, state) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{defaults_id}/state"),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{state}");
        assert_eq!(state["state"], "active", "{state}");
        harness.finish().await;
    }

    /// Invalid initial values are refused before the app row exists: the
    /// caller sees the same 400 the separate mutations give, and no slug is
    /// left behind.
    #[tokio::test]
    async fn create_refuses_invalid_policy_before_creating_anything() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(
            pool,
            &[
                Scope::InstanceProjects,
                Scope::InstanceLimits,
                Scope::InstanceState,
            ],
        )
        .await;
        let invalid_state = serde_json::json!({
            "slug": "policy-bad-state",
            "name": "Bad State",
            "state": "quarantined",
            "idempotencyKey": "bad-state-1",
        });
        let (status, _, _) = created_project(&harness, &bearer, invalid_state).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            db::get_app_by_slug(pool, "policy-bad-state")
                .await
                .expect("slug lookup")
                .is_none(),
            "an invalid state must not create a project"
        );
        for (slug, limits) in [
            ("policy-bad-memory", serde_json::json!({"memoryMb": 1})),
            ("policy-bad-cpu", serde_json::json!({"cpuMaxPercent": 0})),
            (
                "policy-bad-cpu-high",
                serde_json::json!({"cpuMaxPercent": 4_000}),
            ),
            ("policy-bad-pids", serde_json::json!({"pidsMax": 1})),
            (
                "policy-bad-pids-high",
                serde_json::json!({"pidsMax": 5_000}),
            ),
            ("policy-bad-rpm", serde_json::json!({"clientRpm": -1})),
            (
                "policy-bad-index",
                serde_json::json!({"indexPolicy": "INDEX"}),
            ),
            ("policy-bad-sleep", serde_json::json!({"sleepAfterS": 5})),
        ] {
            let (status, _, _) = created_project(
                &harness,
                &bearer,
                serde_json::json!({
                    "slug": slug,
                    "name": slug,
                    "limits": limits,
                    "idempotencyKey": format!("{slug}-1"),
                }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{slug}");
            assert!(
                db::get_app_by_slug(pool, slug)
                    .await
                    .expect("slug lookup")
                    .is_none(),
                "an invalid limit must not create {slug}"
            );
        }
        harness.finish().await;
    }

    /// `instance:projects` alone cannot smuggle a policy past the separate
    /// mutation scopes, and a refused create leaves no project behind.
    #[tokio::test]
    async fn create_policy_needs_its_own_scope_over_http() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(pool, &[Scope::InstanceProjects, Scope::ProjectRead]).await;
        let (status, _, body) = created_project(
            &harness,
            &bearer,
            serde_json::json!({
                "slug": "policy-no-limits-scope",
                "name": "No Limits Scope",
                "limits": {"clientRpm": 10},
                "idempotencyKey": "no-limits-scope-1",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(db::get_app_by_slug(pool, "policy-no-limits-scope")
            .await
            .expect("slug lookup")
            .is_none());
        let (status, _, body) = created_project(
            &harness,
            &bearer,
            serde_json::json!({
                "slug": "policy-no-state-scope",
                "name": "No State Scope",
                "state": "held",
                "idempotencyKey": "no-state-scope-1",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(db::get_app_by_slug(pool, "policy-no-state-scope")
            .await
            .expect("slug lookup")
            .is_none());
        harness.finish().await;
    }

    /// The receipt identity covers the normalized initial policy: an
    /// explicit default replays an absent-policy create, a changed limit or
    /// state is a 409, and a replay never re-applies the policy over later
    /// mutations.
    #[tokio::test]
    async fn create_policy_receipt_replays_conflicts_and_never_resets_over_http() {
        let harness = Harness::new().await;
        let bearer = scope_bearer(
            &harness.state.pool,
            &[
                Scope::InstanceProjects,
                Scope::InstanceLimits,
                Scope::InstanceState,
                Scope::ProjectRead,
            ],
        )
        .await;
        let body = serde_json::json!({
            "slug": "policy-replay",
            "name": "Policy Replay",
            "labels": {"outer.owner": "user-1"},
            "limits": {"clientRpm": 200, "indexPolicy": "noindex"},
            "state": "held",
            "idempotencyKey": "policy-replay-1",
        });
        let (status, id, created) = created_project(&harness, &bearer, body.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let (status, replayed_id, replayed) =
            created_project(&harness, &bearer, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{replayed}");
        assert_eq!(replayed_id, id);
        // An explicit default is the same normalized policy as no policy at
        // all: the second request replays the first project.
        let defaults = serde_json::json!({
            "slug": "policy-normalized",
            "name": "Normalized",
            "idempotencyKey": "policy-normalized-1",
        });
        let (status, normalized_id, created) = created_project(&harness, &bearer, defaults).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let explicit_defaults = serde_json::json!({
            "slug": "policy-normalized",
            "name": "Normalized",
            "limits": {},
            "state": "active",
            "idempotencyKey": "policy-normalized-1",
        });
        let (status, same_id, replayed) =
            created_project(&harness, &bearer, explicit_defaults).await;
        assert_eq!(status, StatusCode::OK, "{replayed}");
        assert_eq!(same_id, normalized_id);
        // A changed limit or state is a different request for the key.
        for changed in [
            serde_json::json!({
                "slug": "policy-replay",
                "name": "Policy Replay",
                "labels": {"outer.owner": "user-1"},
                "limits": {"clientRpm": 201, "indexPolicy": "noindex"},
                "state": "held",
                "idempotencyKey": "policy-replay-1",
            }),
            serde_json::json!({
                "slug": "policy-replay",
                "name": "Policy Replay",
                "labels": {"outer.owner": "user-1"},
                "limits": {"clientRpm": 200, "indexPolicy": "noindex"},
                "state": "suspended",
                "idempotencyKey": "policy-replay-1",
            }),
        ] {
            let (status, _, conflict) = created_project(&harness, &bearer, changed).await;
            assert_eq!(status, StatusCode::CONFLICT, "{conflict}");
            assert_eq!(
                conflict.get("code").and_then(|v| v.as_str()),
                Some("idempotency_key_mismatch"),
                "{conflict}"
            );
        }
        // Later settings changes stick: the replay returns the project but
        // does not re-apply its initial policy.
        let (status, _) = http(
            &harness,
            "PUT",
            &format!("/api/v1/projects/{id}/limits"),
            Some(&bearer),
            Some(serde_json::json!({"clientRpm": 500})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = http(
            &harness,
            "PUT",
            &format!("/api/v1/projects/{id}/state"),
            Some(&bearer),
            Some(serde_json::json!({"state": "active"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, replayed_id, replayed) = created_project(&harness, &bearer, body).await;
        assert_eq!(status, StatusCode::OK, "{replayed}");
        assert_eq!(replayed_id, id);
        let (status, limits) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{id}/limits"),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{limits}");
        assert_eq!(
            limits["clientRpm"], 500,
            "replay must not reset a later limits write: {limits}"
        );
        let (status, state) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{id}/state"),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{state}");
        assert_eq!(
            state["state"], "active",
            "replay must not reset a later state write: {state}"
        );
        harness.finish().await;
    }

    /// A caller that disconnects after its create started must not strand
    /// the project between row and receipt: the owned mutation finishes the
    /// labels and policy, records one receipt, and a same-key retry replays.
    #[tokio::test]
    async fn aborted_create_still_finishes_policy_and_retry_replays() {
        use axum::http::{header, Request};
        use tower::ServiceExt as _;
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(
            pool,
            &[
                Scope::InstanceProjects,
                Scope::InstanceLimits,
                Scope::InstanceState,
                Scope::ProjectRead,
            ],
        )
        .await;
        let body = serde_json::json!({
            "slug": "policy-abort",
            "name": "Policy Abort",
            "labels": {"outer.owner": "user-abort"},
            "limits": {"clientRpm": 90, "indexPolicy": "noindex"},
            "state": "held",
            "idempotencyKey": "abort-key-1",
        });
        let started = crate::service::detached::started("create-request:policy-abort");
        let done = crate::service::detached::finished("create-request:policy-abort");
        // Gate the app row: the create waits on the slug's WAL guard, so
        // nothing exists before the caller disappears.
        let gate = harness.state.wal.lock("policy-abort").await;
        let caller = tokio::spawn({
            let router = harness.router.clone();
            let bearer = bearer.clone();
            let body = body.clone();
            async move {
                router
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/api/v1/projects")
                            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(axum::body::Body::from(body.to_string()))
                            .expect("request"),
                    )
                    .await
            }
        });
        // Wait for the handler's owned mutation to exist, then drop the
        // caller exactly like a disconnected control plane. The mutation
        // itself is blocked on the gate above, so no row exists yet.
        tokio::time::timeout(std::time::Duration::from_secs(10), started.notified())
            .await
            .expect("the handler spawned its owned create");
        caller.abort();
        let _ = caller.await;
        drop(gate);
        // The detached mutation, not the caller, finishes the create.
        tokio::time::timeout(std::time::Duration::from_secs(10), done.notified())
            .await
            .expect("the dropped caller's create finished");
        let app = db::get_app_by_slug(pool, "policy-abort")
            .await
            .expect("slug lookup")
            .expect("the aborted caller's project exists");
        let receipts: (i64,) =
            sqlx::query_as("SELECT count(*) FROM project_create_idempotency WHERE idem_key = ?")
                .bind("abort-key-1")
                .fetch_one(pool)
                .await
                .expect("receipt count");
        assert_eq!(receipts.0, 1, "exactly one receipt");
        let pending: (i64,) =
            sqlx::query_as("SELECT count(*) FROM project_create_pending WHERE idem_key = ?")
                .bind("abort-key-1")
                .fetch_one(pool)
                .await
                .expect("pending count");
        assert_eq!(pending.0, 0, "the in-flight identity is gone");
        assert_eq!(
            db::get_project_state(pool, &app.id).await.expect("state"),
            "held"
        );
        let (status, limits) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{}/limits", app.id),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{limits}");
        assert_eq!(limits["clientRpm"], 90, "{limits}");
        assert_eq!(limits["indexPolicy"], "noindex", "{limits}");
        let (status, project) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{}", app.id),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{project}");
        assert_eq!(project["labels"]["outer.owner"], "user-abort", "{project}");
        // The same key replays the finished project, never a second create.
        let (status, replayed_id, replayed) = created_project(&harness, &bearer, body).await;
        assert_eq!(status, StatusCode::OK, "{replayed}");
        assert_eq!(replayed_id, app.id);
        let apps: (i64,) = sqlx::query_as("SELECT count(*) FROM app WHERE slug = ?")
            .bind("policy-abort")
            .fetch_one(pool)
            .await
            .expect("app count");
        assert_eq!(apps.0, 1, "one live project");
        harness.finish().await;
    }

    /// Fire one `/api/v1/projects` POST on the real router in its own task, so a
    /// test can race two requests or drop one mid-flight.
    fn post_project(
        harness: &Harness,
        bearer: String,
        body: serde_json::Value,
    ) -> tokio::task::JoinHandle<(StatusCode, serde_json::Value)> {
        use tower::ServiceExt as _;
        let router = harness.router.clone();
        tokio::spawn(async move {
            let res = router
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/api/v1/projects")
                        .header(
                            axum::http::header::AUTHORIZATION,
                            format!("Bearer {bearer}"),
                        )
                        .header(axum::http::header::CONTENT_TYPE, "application/json")
                        .body(axum::body::Body::from(body.to_string()))
                        .expect("request"),
                )
                .await
                .expect("router call");
            let status = res.status();
            let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
                .await
                .expect("body");
            (status, serde_json::from_slice(&bytes).unwrap_or_default())
        })
    }

    async fn count_where(pool: &sqlx::SqlitePool, sql: &'static str, value: &str) -> i64 {
        let (n,): (i64,) = sqlx::query_as(sql)
            .bind(value)
            .fetch_one(pool)
            .await
            .expect("count query");
        n
    }

    /// A same-key retry that arrives while the first finalizer is paused must
    /// wait on the key, not run a second finalize: one receipt, one project.
    #[tokio::test]
    async fn same_key_retry_waits_for_the_paused_finalizer() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(
            pool,
            &[
                Scope::InstanceProjects,
                Scope::InstanceLimits,
                Scope::InstanceState,
                Scope::ProjectRead,
            ],
        )
        .await;
        let key = "pause-key-1";
        let body = serde_json::json!({
            "slug": "policy-paused",
            "name": "Policy Paused",
            "labels": {"outer.owner": "user-pause"},
            "limits": {"clientRpm": 55},
            "state": "held",
            "idempotencyKey": key,
        });
        let attempts = test_hooks::attempt_started(key);
        let gate = test_hooks::install_finalize_gate(key);
        let first = post_project(&harness, bearer.clone(), body.clone());
        tokio::time::timeout(std::time::Duration::from_secs(10), attempts.notified())
            .await
            .expect("first attempt started");
        tokio::time::timeout(std::time::Duration::from_secs(10), gate.reached.notified())
            .await
            .expect("first finalizer paused");
        // The retry starts only now, while the first finalizer holds the key.
        let retry = post_project(&harness, bearer.clone(), body);
        tokio::time::timeout(std::time::Duration::from_secs(10), attempts.notified())
            .await
            .expect("retry attempt started");
        // The retry is still blocked on the key: it cannot finish (or write a
        // receipt) while the first finalizer is paused. Without serialization
        // it would finish here and write the receipt first.
        let mut retry = retry;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(250), &mut retry)
                .await
                .is_err(),
            "the retry finalized while the first finalizer was paused"
        );
        // The retry is blocked before any receipt exists; the first attempt's
        // row and in-flight identity are the only writes so far.
        assert_eq!(
            count_where(
                pool,
                "SELECT count(*) FROM project_create_idempotency WHERE idem_key = ?",
                key
            )
            .await,
            0
        );
        assert_eq!(
            count_where(
                pool,
                "SELECT count(*) FROM project_create_pending WHERE idem_key = ?",
                key
            )
            .await,
            1
        );
        assert_eq!(
            count_where(
                pool,
                "SELECT count(*) FROM app WHERE slug = ?",
                "policy-paused"
            )
            .await,
            1
        );
        gate.release.notify_one();
        let (first_status, created) =
            tokio::time::timeout(std::time::Duration::from_secs(10), first)
                .await
                .expect("first finished")
                .expect("first task");
        let (retry_status, replayed) =
            tokio::time::timeout(std::time::Duration::from_secs(10), retry)
                .await
                .expect("retry finished")
                .expect("retry task");
        assert_eq!(first_status, StatusCode::CREATED, "{created}");
        assert_eq!(retry_status, StatusCode::OK, "{replayed}");
        assert_eq!(replayed["slug"], "policy-paused", "{replayed}");
        assert_eq!(
            count_where(
                pool,
                "SELECT count(*) FROM project_create_idempotency WHERE idem_key = ?",
                key
            )
            .await,
            1
        );
        assert_eq!(
            count_where(
                pool,
                "SELECT count(*) FROM project_create_pending WHERE idem_key = ?",
                key
            )
            .await,
            0
        );
        harness.finish().await;
    }

    /// One key, two different bodies: the loser reaches exactly one receipt,
    /// gets the 409 code (never a 500), and leaves no app or pending row.
    #[tokio::test]
    async fn same_key_different_slug_reaches_one_receipt_and_a_409() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(
            pool,
            &[
                Scope::InstanceProjects,
                Scope::InstanceLimits,
                Scope::InstanceState,
            ],
        )
        .await;
        let key = "split-key-1";
        let first_body = serde_json::json!({
            "slug": "policy-key-a",
            "name": "Key A",
            "limits": {"clientRpm": 11},
            "idempotencyKey": key,
        });
        let second_body = serde_json::json!({
            "slug": "policy-key-b",
            "name": "Key B",
            "limits": {"clientRpm": 12},
            "idempotencyKey": key,
        });
        let attempts = test_hooks::attempt_started(key);
        let gate = test_hooks::install_start_gate(key);
        let first = post_project(&harness, bearer.clone(), first_body);
        tokio::time::timeout(std::time::Duration::from_secs(10), attempts.notified())
            .await
            .expect("first attempt started");
        tokio::time::timeout(std::time::Duration::from_secs(10), gate.reached.notified())
            .await
            .expect("first create paused holding the key");
        let second = post_project(&harness, bearer.clone(), second_body);
        tokio::time::timeout(std::time::Duration::from_secs(10), attempts.notified())
            .await
            .expect("second attempt started");
        // The competing body is blocked on the key, not racing this create's
        // receipt/pending writes (which would be the 500/pending-PK race).
        let mut second = second;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(250), &mut second)
                .await
                .is_err(),
            "the competing body ran while the first create held the key"
        );
        assert_eq!(
            count_where(
                pool,
                "SELECT count(*) FROM project_create_idempotency WHERE idem_key = ?",
                key
            )
            .await,
            0
        );
        gate.release.notify_one();
        let (first_status, first) = tokio::time::timeout(std::time::Duration::from_secs(10), first)
            .await
            .expect("first finished")
            .expect("first task");
        let (second_status, second) =
            tokio::time::timeout(std::time::Duration::from_secs(10), second)
                .await
                .expect("second finished")
                .expect("second task");
        assert_eq!(first_status, StatusCode::CREATED, "{first}");
        assert_eq!(second_status, StatusCode::CONFLICT, "{second}");
        assert_eq!(
            second.get("code").and_then(|v| v.as_str()),
            Some("idempotency_key_mismatch"),
            "{second}"
        );
        assert_eq!(
            count_where(
                pool,
                "SELECT count(*) FROM project_create_idempotency WHERE idem_key = ?",
                key
            )
            .await,
            1
        );
        assert_eq!(
            count_where(
                pool,
                "SELECT count(*) FROM project_create_pending WHERE idem_key = ?",
                key
            )
            .await,
            0
        );
        assert_eq!(
            count_where(
                pool,
                "SELECT count(*) FROM app WHERE slug = ?",
                "policy-key-a"
            )
            .await,
            1
        );
        assert_eq!(
            count_where(
                pool,
                "SELECT count(*) FROM app WHERE slug = ?",
                "policy-key-b"
            )
            .await,
            0,
            "the losing body never leaves an app behind"
        );
        harness.finish().await;
    }

    /// A finalize failure must never delete a project that a live receipt
    /// already names, and a stale pending cleanup is exact per project.
    #[tokio::test]
    async fn failed_finalize_spares_a_project_a_live_receipt_names() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(
            pool,
            &[
                Scope::InstanceProjects,
                Scope::InstanceLimits,
                Scope::InstanceState,
                Scope::ProjectRead,
            ],
        )
        .await;
        let access = authority::authenticate(pool, &bearer)
            .await
            .expect("authenticate")
            .expect("live grant");
        let key = "heal-key-1";
        let labels: BTreeMap<String, String> =
            [("outer.owner".to_string(), "user-heal".to_string())].into();
        let policy = normalize_initial_policy(None, Some(&PutLimitsBody::default()));
        let body_hash = create_body_hash("policy-heal", "Policy Heal", &labels, &policy);
        let app = db::create_app_with_pending(
            pool,
            &harness.state.config,
            db::NewApp {
                name: "Policy Heal",
                slug: "policy-heal",
                user_id: "local",
                subdomain: "policy-heal.localhost",
                listen: 30400,
                internal: 30401,
            },
            Some(&db::NewCreatePending {
                idem_key: key,
                principal_id: &access.principal_id,
                body_hash: &body_hash,
            }),
        )
        .await
        .expect("seed pending app");
        // A concurrent finalizer completed this key first.
        sqlx::query(
            "INSERT INTO project_create_idempotency              (idem_key, project_id, principal_id, body_hash, created_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(key)
        .bind(&app.id)
        .bind(&access.principal_id)
        .bind(&body_hash)
        .bind(crate::models::now_iso())
        .execute(pool)
        .await
        .expect("seed receipt");
        let (project, created) = compensate_failed_finalize(
            &harness.state,
            &access,
            &app.id,
            key,
            &body_hash,
            "initial state",
            "injected failure",
        )
        .await
        .expect("a live receipt answers instead of deleting");
        assert_eq!(project.id, app.id);
        assert!(!created, "not this call's create");
        assert!(
            db::get_app(pool, &app.id)
                .await
                .expect("app lookup")
                .is_some(),
            "the receipt-named project survives the failed finalize"
        );
        assert_eq!(
            count_where(
                pool,
                "SELECT count(*) FROM project_create_pending WHERE idem_key = ?",
                key
            )
            .await,
            0
        );
        // A newer create may own the same key for another project; a stale
        // cleanup for the old project must leave that row alone.
        let other = db::create_app_with_pending(
            pool,
            &harness.state.config,
            db::NewApp {
                name: "Policy Heal Other",
                slug: "policy-heal-other",
                user_id: "local",
                subdomain: "policy-heal-other.localhost",
                listen: 30402,
                internal: 30403,
            },
            Some(&db::NewCreatePending {
                idem_key: key,
                principal_id: &access.principal_id,
                body_hash: &body_hash,
            }),
        )
        .await
        .expect("newer pending identity");
        db::delete_create_pending(pool, key, &app.id)
            .await
            .expect("stale cleanup");
        let (survivor,): (String,) =
            sqlx::query_as("SELECT project_id FROM project_create_pending WHERE idem_key = ?")
                .bind(key)
                .fetch_one(pool)
                .await
                .expect("newer identity survives");
        assert_eq!(survivor, other.id);
        harness.finish().await;
    }

    /// A crash between the app row and the receipt leaves a pending identity;
    /// the same key resumes that exact project, and another key never adopts
    /// it by slug.
    #[tokio::test]
    async fn pending_create_from_a_crash_is_resumed_not_adopted() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(
            pool,
            &[
                Scope::InstanceProjects,
                Scope::InstanceLimits,
                Scope::InstanceState,
                Scope::ProjectRead,
            ],
        )
        .await;
        let access = authority::authenticate(pool, &bearer)
            .await
            .expect("authenticate")
            .expect("live grant");
        let labels: BTreeMap<String, String> =
            [("outer.owner".to_string(), "user-crash".to_string())].into();
        let limits = PutLimitsBody {
            client_rpm: Some(77),
            index_policy: Some("noindex".into()),
            ..Default::default()
        };
        let policy = normalize_initial_policy(Some("held"), Some(&limits));
        let body_hash = create_body_hash("policy-orphan", "Policy Orphan", &labels, &policy);
        // The state a crash after the atomic app/state/limits/pending commit
        // leaves: the limit policy is already there, not re-applied on resume.
        let app = db::create_app_initial(
            pool,
            &harness.state.config,
            db::NewApp {
                name: "Policy Orphan",
                slug: "policy-orphan",
                user_id: "local",
                subdomain: "policy-orphan.localhost",
                listen: 30300,
                internal: 30301,
            },
            Some(&db::NewCreatePending {
                idem_key: "orphan-key-1",
                principal_id: &access.principal_id,
                body_hash: &body_hash,
            }),
            Some("held"),
            None,
            Some(&db::NewLimits {
                client_rpm: Some(77),
                app_rpm: None,
                memory_mb: None,
                cpu_max_percent: None,
                pids_max: None,
                sleep_after_s: None,
                monthly_cap: None,
                index_policy: "noindex".into(),
                log_retention_days: None,
                backups_keep: None,
            }),
        )
        .await
        .expect("seed crashed create");
        assert_eq!(
            db::get_app_limit(pool, &app.id)
                .await
                .expect("limit row")
                .client_rpm,
            Some(77),
            "the create transaction committed the limit policy with the row"
        );
        // Another key sees a taken slug, never this key's in-flight project.
        let (status, _, other) = created_project(
            &harness,
            &bearer,
            serde_json::json!({
                "slug": "policy-orphan",
                "name": "Policy Orphan",
                "labels": {"outer.owner": "user-crash"},
                "idempotencyKey": "orphan-other-key",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{other}");
        assert_eq!(
            db::get_project_state(pool, &app.id).await.expect("state"),
            "held",
            "a refused key applies no policy and leaves the committed state alone"
        );
        // The same principal, key, and body resume the exact project.
        let (status, resumed_id, resumed) = created_project(
            &harness,
            &bearer,
            serde_json::json!({
                "slug": "policy-orphan",
                "name": "Policy Orphan",
                "labels": {"outer.owner": "user-crash"},
                "limits": {"clientRpm": 77, "indexPolicy": "noindex"},
                "state": "held",
                "idempotencyKey": "orphan-key-1",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resumed}");
        assert_eq!(
            resumed_id, app.id,
            "resumed the crashed project, not a new one"
        );
        assert_eq!(
            db::get_project_state(pool, &app.id).await.expect("state"),
            "held"
        );
        let (status, limits) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{}/limits", app.id),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{limits}");
        assert_eq!(limits["clientRpm"], 77, "{limits}");
        assert_eq!(limits["indexPolicy"], "noindex", "{limits}");
        let receipts: (i64,) =
            sqlx::query_as("SELECT count(*) FROM project_create_idempotency WHERE idem_key = ?")
                .bind("orphan-key-1")
                .fetch_one(pool)
                .await
                .expect("receipt count");
        assert_eq!(receipts.0, 1, "exactly one receipt");
        let pending: (i64,) =
            sqlx::query_as("SELECT count(*) FROM project_create_pending WHERE idem_key = ?")
                .bind("orphan-key-1")
                .fetch_one(pool)
                .await
                .expect("pending count");
        assert_eq!(pending.0, 0, "the in-flight identity is gone");
        let apps: (i64,) = sqlx::query_as("SELECT count(*) FROM app WHERE slug = ?")
            .bind("policy-orphan")
            .fetch_one(pool)
            .await
            .expect("app count");
        assert_eq!(apps.0, 1, "one live project");
        harness.finish().await;
    }
    /// The requested non-active state and its consistent desire are visible
    /// as soon as the app row exists, before finalize's side effects run.
    #[tokio::test]
    async fn initial_held_is_visible_while_finalize_is_blocked() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(
            pool,
            &[
                Scope::InstanceProjects,
                Scope::InstanceState,
                Scope::ProjectRead,
            ],
        )
        .await;
        let key = "held-before-finalize-1";
        let attempts = test_hooks::attempt_started(key);
        let gate = test_hooks::install_finalize_gate(key);
        let body = serde_json::json!({
            "slug": "held-before-finalize",
            "name": "Held Before Finalize",
            "labels": {"outer.owner": "user-visible"},
            "state": "held",
            "idempotencyKey": key,
        });
        let first = post_project(&harness, bearer.clone(), body);
        tokio::time::timeout(std::time::Duration::from_secs(10), attempts.notified())
            .await
            .expect("create started");
        tokio::time::timeout(std::time::Duration::from_secs(10), gate.reached.notified())
            .await
            .expect("finalize paused");
        let app = db::get_app_by_slug(pool, "held-before-finalize")
            .await
            .expect("lookup")
            .expect("app row committed before finalize");
        assert_eq!(
            db::get_project_state(pool, &app.id).await.expect("state"),
            "held",
            "the requested state must commit with the app row"
        );
        assert_eq!(
            app.desired_state,
            DesiredState::Stopped,
            "held project must not run"
        );
        let (status, state) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{}/state", app.id),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{state}");
        assert_eq!(state["state"], "held", "{state}");
        gate.release.notify_one();
        let (status, created) = tokio::time::timeout(std::time::Duration::from_secs(10), first)
            .await
            .expect("create finished")
            .expect("create task");
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["id"], app.id, "{created}");
        assert_eq!(
            db::get_project_state(pool, &app.id).await.expect("state"),
            "held"
        );
        harness.finish().await;
    }

    /// A lifecycle decision that lands while finalize is paused must survive
    /// finalize and an idempotent replay; the create never reopens it.
    #[tokio::test]
    async fn finalize_and_replay_do_not_overwrite_a_concurrent_state() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(
            pool,
            &[
                Scope::InstanceProjects,
                Scope::InstanceState,
                Scope::ProjectRead,
            ],
        )
        .await;
        let key = "held-concurrent-state-1";
        let attempts = test_hooks::attempt_started(key);
        let gate = test_hooks::install_finalize_gate(key);
        let body = serde_json::json!({
            "slug": "held-concurrent-state",
            "name": "Held Concurrent State",
            "labels": {},
            "state": "held",
            "idempotencyKey": key,
        });
        let first = post_project(&harness, bearer.clone(), body.clone());
        tokio::time::timeout(std::time::Duration::from_secs(10), attempts.notified())
            .await
            .expect("create started");
        tokio::time::timeout(std::time::Duration::from_secs(10), gate.reached.notified())
            .await
            .expect("finalize paused");
        let app = db::get_app_by_slug(pool, "held-concurrent-state")
            .await
            .expect("lookup")
            .expect("app row");
        let (status, suspended) = http(
            &harness,
            "PUT",
            &format!("/api/v1/projects/{}/state", app.id),
            Some(&bearer),
            Some(serde_json::json!({"state": "suspended"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{suspended}");
        gate.release.notify_one();
        let (status, created) = tokio::time::timeout(std::time::Duration::from_secs(10), first)
            .await
            .expect("create finished")
            .expect("create task");
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(
            db::get_project_state(pool, &app.id).await.expect("state"),
            "suspended",
            "finalize must not restore the create body's held state"
        );
        let (status, replayed) = http(
            &harness,
            "POST",
            "/api/v1/projects",
            Some(&bearer),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{replayed}");
        assert_eq!(replayed["id"], app.id, "{replayed}");
        assert_eq!(
            db::get_project_state(pool, &app.id).await.expect("state"),
            "suspended",
            "an idempotent replay must preserve the lifecycle decision"
        );
        harness.finish().await;
    }

    /// Every supported requested state commits with the matching desire.
    #[tokio::test]
    async fn every_initial_state_commits_with_consistent_desire() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        for (index, (state, desired)) in [
            ("active", DesiredState::Running),
            ("sleeping", DesiredState::Running),
            ("held", DesiredState::Stopped),
            ("suspended", DesiredState::Stopped),
            ("expired", DesiredState::Stopped),
        ]
        .into_iter()
        .enumerate()
        {
            let slug = format!("initial-state-{state}");
            let app = db::create_app_with_pending_and_state(
                pool,
                &harness.state.config,
                db::NewApp {
                    name: &slug,
                    slug: &slug,
                    user_id: "local",
                    subdomain: &format!("{slug}.localhost"),
                    listen: 39_100 + index as i64,
                    internal: 39_200 + index as i64,
                },
                None,
                Some(state),
                None,
            )
            .await
            .expect("create with state");
            assert_eq!(app.desired_state, desired, "{state}");
            assert_eq!(
                db::get_project_state(pool, &app.id).await.expect("state"),
                state
            );
        }
        harness.finish().await;
    }

    /// A failed state insert rolls back the app row and the pending identity
    /// with it; no default-active project is left behind.
    #[tokio::test]
    async fn atomic_create_rolls_back_when_the_initial_state_cannot_commit() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let result = db::create_app_with_pending_and_state(
            pool,
            &harness.state.config,
            db::NewApp {
                name: "Bad State",
                slug: "bad-initial-state",
                user_id: "local",
                subdomain: "bad-initial-state.localhost",
                listen: 39_300,
                internal: 39_301,
            },
            Some(&db::NewCreatePending {
                idem_key: "bad-initial-state-key",
                principal_id: "test",
                body_hash: "hash",
            }),
            Some("bogus"),
            None,
        )
        .await;
        assert!(result.is_err(), "the CHECK must reject the state row");
        assert_eq!(
            count_where(
                pool,
                "SELECT count(*) FROM app WHERE slug = ?",
                "bad-initial-state"
            )
            .await,
            0,
            "the app row must roll back with the failed state insert"
        );
        assert_eq!(
            count_where(
                pool,
                "SELECT count(*) FROM project_create_pending WHERE idem_key = ?",
                "bad-initial-state-key"
            )
            .await,
            0,
            "the pending identity must roll back too"
        );
        harness.finish().await;
    }
    /// An explicit hold that lands while finalize is paused must survive
    /// finalize and a replay, even when the create body asked for `active`.
    #[tokio::test]
    async fn finalize_does_not_reopen_a_concurrent_held_state() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(
            pool,
            &[
                Scope::InstanceProjects,
                Scope::InstanceState,
                Scope::ProjectRead,
            ],
        )
        .await;
        let key = "active-concurrent-held-1";
        let attempts = test_hooks::attempt_started(key);
        let gate = test_hooks::install_finalize_gate(key);
        let body = serde_json::json!({
            "slug": "active-concurrent-held",
            "name": "Active Concurrent Held",
            "labels": {},
            "state": "active",
            "idempotencyKey": key,
        });
        let first = post_project(&harness, bearer.clone(), body.clone());
        tokio::time::timeout(std::time::Duration::from_secs(10), attempts.notified())
            .await
            .expect("create started");
        tokio::time::timeout(std::time::Duration::from_secs(10), gate.reached.notified())
            .await
            .expect("finalize paused");
        let app = db::get_app_by_slug(pool, "active-concurrent-held")
            .await
            .expect("lookup")
            .expect("app row");
        let (status, held) = http(
            &harness,
            "PUT",
            &format!("/api/v1/projects/{}/state", app.id),
            Some(&bearer),
            Some(serde_json::json!({"state": "held"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{held}");
        gate.release.notify_one();
        let (status, created) = tokio::time::timeout(std::time::Duration::from_secs(10), first)
            .await
            .expect("create finished")
            .expect("create task");
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(
            db::get_project_state(pool, &app.id).await.expect("state"),
            "held",
            "finalize must not restore the create body's active state"
        );
        let (status, replayed) = http(
            &harness,
            "POST",
            "/api/v1/projects",
            Some(&bearer),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{replayed}");
        assert_eq!(
            db::get_project_state(pool, &app.id).await.expect("state"),
            "held",
            "a replay must preserve the concurrent hold"
        );
        harness.finish().await;
    }

    /// A migration fence published while finalize is paused owns the
    /// lifecycle: finalize must neither overwrite its hold nor delete the
    /// project.
    #[tokio::test]
    async fn finalize_does_not_reopen_a_concurrent_fence() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(
            pool,
            &[
                Scope::InstanceProjects,
                Scope::InstanceState,
                Scope::ProjectRead,
            ],
        )
        .await;
        let key = "active-concurrent-fence-1";
        let attempts = test_hooks::attempt_started(key);
        let gate = test_hooks::install_finalize_gate(key);
        let body = serde_json::json!({
            "slug": "active-concurrent-fence",
            "name": "Active Concurrent Fence",
            "labels": {},
            "state": "active",
            "idempotencyKey": key,
        });
        let first = post_project(&harness, bearer.clone(), body);
        tokio::time::timeout(std::time::Duration::from_secs(10), attempts.notified())
            .await
            .expect("create started");
        tokio::time::timeout(std::time::Duration::from_secs(10), gate.reached.notified())
            .await
            .expect("finalize paused");
        let app = db::get_app_by_slug(pool, "active-concurrent-fence")
            .await
            .expect("lookup")
            .expect("app row");
        let begun = db::fence::begin(pool, &app.id, "fence-create", "idem-create", "test")
            .await
            .expect("fence begins");
        assert!(matches!(begun, db::fence::BeginFence::Started(_)));
        gate.release.notify_one();
        let (status, created) = tokio::time::timeout(std::time::Duration::from_secs(10), first)
            .await
            .expect("create finished")
            .expect("create task");
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert!(
            db::fence::active(pool, &app.id)
                .await
                .expect("fence read")
                .is_some(),
            "the create must not release the fence"
        );
        assert_eq!(
            db::get_project_state(pool, &app.id).await.expect("state"),
            "held",
            "the fence's hold must survive finalize"
        );
        assert_eq!(
            db::get_app(pool, &app.id)
                .await
                .expect("app read")
                .expect("app")
                .desired_state,
            DesiredState::Stopped,
            "the fence's stopped desire must survive finalize"
        );
        harness.finish().await;
    }
    /// A destination create commits held/stopped + its quarantine embargo with
    /// the app row, stays gate-free of a default-active window, and replays
    /// the same operation/generation.
    #[tokio::test]
    async fn embargo_create_is_atomic_and_idempotent() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(
            pool,
            &[
                Scope::InstanceProjects,
                Scope::InstanceState,
                Scope::ProjectRead,
            ],
        )
        .await;
        let key = "embargo-create-1";
        let attempts = test_hooks::attempt_started(key);
        let gate = test_hooks::install_finalize_gate(key);
        let body = serde_json::json!({
            "slug": "embargo-dest",
            "name": "Embargo Dest",
            "labels": {},
            "state": "held",
            "writeEmbargo": {
                "kind": "transfer_destination",
                "operationKey": "op-1",
            },
            "idempotencyKey": key,
        });
        let first = post_project(&harness, bearer.clone(), body.clone());
        tokio::time::timeout(std::time::Duration::from_secs(10), attempts.notified())
            .await
            .expect("create started");
        tokio::time::timeout(std::time::Duration::from_secs(10), gate.reached.notified())
            .await
            .expect("finalize paused");
        let app = db::get_app_by_slug(pool, "embargo-dest")
            .await
            .expect("lookup")
            .expect("app row");
        assert_eq!(
            db::get_project_state(pool, &app.id).await.expect("state"),
            "held"
        );
        assert_eq!(app.desired_state, DesiredState::Stopped);
        let guard = db::embargo::get(pool, &app.id)
            .await
            .expect("guard read")
            .expect("guard row");
        assert_eq!(guard.kind, "transfer_destination");
        assert_eq!(guard.operation_key, "op-1");
        assert_eq!(guard.phase, "quarantine");
        assert!(!guard.generation.is_empty());
        // A normal state writer cannot release it while the finalizer is paused.
        let (status, refused) = http(
            &harness,
            "PUT",
            &format!("/api/v1/projects/{}/state", app.id),
            Some(&bearer),
            Some(serde_json::json!({"state": "active"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        gate.release.notify_one();
        let (status, created) = tokio::time::timeout(std::time::Duration::from_secs(10), first)
            .await
            .expect("create finished")
            .expect("create task");
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["id"], app.id, "{created}");
        let generation = db::embargo::get(pool, &app.id)
            .await
            .expect("guard read")
            .expect("guard")
            .generation;
        // Same key and body replays the same project and generation.
        let (status, replayed) = http(
            &harness,
            "POST",
            "/api/v1/projects",
            Some(&bearer),
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{replayed}");
        assert_eq!(replayed["id"], app.id, "{replayed}");
        assert_eq!(
            db::embargo::get(pool, &app.id)
                .await
                .expect("guard read")
                .expect("guard")
                .generation,
            generation
        );
        // A different operation on the same key is a 409, never an adoption.
        let mut changed = body;
        changed["writeEmbargo"]["operationKey"] = serde_json::json!("op-2");
        let (status, mismatch) = http(
            &harness,
            "POST",
            "/api/v1/projects",
            Some(&bearer),
            Some(changed),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{mismatch}");
        harness.finish().await;
    }

    /// A pending plain-held project (no embargo row) is never adopted by a
    /// create that asks for an embargo, even when the stored body hash matches.
    #[tokio::test]
    async fn embargo_create_does_not_adopt_a_plain_held_pending_project() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(
            pool,
            &[
                Scope::InstanceProjects,
                Scope::InstanceState,
                Scope::ProjectRead,
            ],
        )
        .await;
        let access = authority::authenticate(pool, &bearer)
            .await
            .expect("authenticate")
            .expect("grant");
        let embargo_body = WriteEmbargoBody {
            kind: "transfer_destination".into(),
            operation_key: "op-adopt".into(),
        };
        let policy = normalize_initial_policy(Some("held"), None);
        let body_hash = create_body_hash_for(
            "embargo-adopt",
            "Embargo Adopt",
            &BTreeMap::new(),
            &policy,
            Some(&embargo_body),
        );
        let app = db::create_app_with_pending_and_state(
            pool,
            &harness.state.config,
            db::NewApp {
                name: "Embargo Adopt",
                slug: "embargo-adopt",
                user_id: "local",
                subdomain: "embargo-adopt.localhost",
                listen: 39_400,
                internal: 39_401,
            },
            Some(&db::NewCreatePending {
                idem_key: "embargo-adopt-key",
                principal_id: &access.principal_id,
                body_hash: &body_hash,
            }),
            Some("held"),
            None,
        )
        .await
        .expect("seed plain held pending");
        let (status, refused) = http(
            &harness,
            "POST",
            "/api/v1/projects",
            Some(&bearer),
            Some(serde_json::json!({
                "slug": "embargo-adopt",
                "name": "Embargo Adopt",
                "labels": {},
                "state": "held",
                "writeEmbargo": {
                    "kind": "transfer_destination",
                    "operationKey": "op-adopt",
                },
                "idempotencyKey": "embargo-adopt-key",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(
            refused["code"], "project_create_embargo_mismatch",
            "{refused}"
        );
        assert!(
            db::embargo::get(pool, &app.id)
                .await
                .expect("guard read")
                .is_none(),
            "the plain project must not gain an embargo row"
        );
        assert_eq!(
            db::get_project_state(pool, &app.id).await.expect("state"),
            "held"
        );
        harness.finish().await;
    }

    /// A transfer destination created with initial limits commits the whole
    /// policy in the create transaction, beside the held state, desired stop,
    /// embargo, and in-flight identity. The ordinary limits writer stays
    /// fenced (it must refuse this project), so there is no post-create write
    /// that could fail; the same key then replays the committed project.
    #[tokio::test]
    async fn embargo_create_applies_initial_limits_atomically_and_replays() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(
            pool,
            &[
                Scope::InstanceProjects,
                Scope::InstanceLimits,
                Scope::InstanceState,
                Scope::ProjectRead,
            ],
        )
        .await;
        let key = "embargo-limits-1";
        let gate = test_hooks::install_finalize_gate(key);
        let body = serde_json::json!({
            "slug": "embargo-limits",
            "name": "Embargo Limits",
            "labels": {"outer.owner": "user-dest"},
            "limits": {
                "clientRpm": 120,
                "appRpm": 80,
                "memoryMb": 256,
                "cpuMaxPercent": 50,
                "pidsMax": 128,
                "sleepAfterS": 120,
                "monthlyCap": 100000,
                "indexPolicy": "noindex",
                "logRetentionDays": 3,
                "backupsKeep": 2,
            },
            "writeEmbargo": {
                "kind": "transfer_destination",
                "operationKey": "op-limits",
            },
            "idempotencyKey": key,
        });
        let first = post_project(&harness, bearer.clone(), body.clone());
        tokio::time::timeout(std::time::Duration::from_secs(10), gate.reached.notified())
            .await
            .expect("finalize paused");
        // Every policy row is visible with the app row, before finalize runs:
        // a concurrent reader never sees a default-active/default-limits
        // destination.
        let app = db::get_app_by_slug(pool, "embargo-limits")
            .await
            .expect("lookup")
            .expect("app row committed");
        assert_eq!(
            db::get_project_state(pool, &app.id).await.expect("state"),
            "held"
        );
        assert_eq!(app.desired_state, DesiredState::Stopped);
        let limit = db::get_app_limit(pool, &app.id).await.expect("limit row");
        assert_eq!(limit.client_rpm, Some(120));
        assert_eq!(limit.app_rpm, Some(80));
        assert_eq!(limit.memory_mb, Some(256));
        assert_eq!(limit.cpu_max_percent, Some(50));
        assert_eq!(limit.pids_max, Some(128));
        assert_eq!(limit.sleep_after_s, Some(120));
        let edge = db::get_project_edge(pool, &app.id).await.expect("edge row");
        assert_eq!(edge.index_policy, "noindex");
        assert_eq!(edge.monthly_cap, Some(100000));
        let retention = crate::service::limits::get_retention(pool, &app.id).await;
        assert_eq!(retention.log_retention_days, Some(3));
        assert_eq!(retention.backups_keep, Some(2));
        let guard = db::embargo::get(pool, &app.id)
            .await
            .expect("guard read")
            .expect("guard");
        assert_eq!(guard.phase, "quarantine");
        assert_eq!(guard.operation_key, "op-limits");
        gate.release.notify_one();
        let (status, created) = tokio::time::timeout(std::time::Duration::from_secs(10), first)
            .await
            .expect("create finished")
            .expect("create task");
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["id"], app.id, "{created}");
        let (status, limits) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{}/limits", app.id),
            Some(&bearer),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{limits}");
        assert_eq!(limits["clientRpm"], 120, "{limits}");
        assert_eq!(limits["indexPolicy"], "noindex", "{limits}");
        assert_eq!(limits["monthlyCap"], 100000, "{limits}");
        assert_eq!(limits["logRetentionDays"], 3, "{limits}");
        assert_eq!(limits["backupsKeep"], 2, "{limits}");
        // A same-key retry neither creates a second project nor rewrites the
        // committed policy.
        let (status, replayed) = http(
            &harness,
            "POST",
            "/api/v1/projects",
            Some(&bearer),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{replayed}");
        assert_eq!(replayed["id"], app.id, "{replayed}");
        let projects: (i64,) = sqlx::query_as("SELECT count(*) FROM app WHERE slug = ?")
            .bind("embargo-limits")
            .fetch_one(pool)
            .await
            .expect("app count");
        assert_eq!(projects.0, 1, "one live project");
        let receipts: (i64,) =
            sqlx::query_as("SELECT count(*) FROM project_create_idempotency WHERE idem_key = ?")
                .bind(key)
                .fetch_one(pool)
                .await
                .expect("receipt count");
        assert_eq!(receipts.0, 1, "exactly one receipt");
        let limit = db::get_app_limit(pool, &app.id).await.expect("limit row");
        assert_eq!(limit.client_rpm, Some(120), "replay left limits alone");
        harness.finish().await;
    }

    /// An embargo create whose initial limits fail validation is refused
    /// before any row: no project, acknowledgement, receipt, pending
    /// identity, or embargo is left behind.
    #[tokio::test]
    async fn embargo_create_with_invalid_limits_leaves_nothing() {
        let harness = Harness::new().await;
        let pool = &harness.state.pool;
        let bearer = scope_bearer(
            pool,
            &[
                Scope::InstanceProjects,
                Scope::InstanceLimits,
                Scope::InstanceState,
            ],
        )
        .await;
        let key = "embargo-bad-limits-1";
        let body = serde_json::json!({
            "slug": "embargo-bad-limits",
            "name": "Embargo Bad Limits",
            "labels": {},
            "limits": {"memoryMb": 1},
            "writeEmbargo": {
                "kind": "transfer_destination",
                "operationKey": "op-bad",
            },
            "idempotencyKey": key,
        });
        let (status, refused) = http(
            &harness,
            "POST",
            "/api/v1/projects",
            Some(&bearer),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        assert!(
            db::get_app_by_slug(pool, "embargo-bad-limits")
                .await
                .expect("slug lookup")
                .is_none(),
            "invalid limits must not create a project"
        );
        let pending: (i64,) =
            sqlx::query_as("SELECT count(*) FROM project_create_pending WHERE idem_key = ?")
                .bind(key)
                .fetch_one(pool)
                .await
                .expect("pending count");
        assert_eq!(pending.0, 0, "no in-flight identity");
        let receipts: (i64,) =
            sqlx::query_as("SELECT count(*) FROM project_create_idempotency WHERE idem_key = ?")
                .bind(key)
                .fetch_one(pool)
                .await
                .expect("receipt count");
        assert_eq!(receipts.0, 0, "no receipt");
        let guards: (i64,) = sqlx::query_as("SELECT count(*) FROM project_write_embargo")
            .fetch_one(pool)
            .await
            .expect("embargo count");
        assert_eq!(guards.0, 0, "no embargo row without a project");
        harness.finish().await;
    }

    #[test]
    fn commit_metadata_is_capped_on_char_boundaries() {
        assert_eq!(truncate_utf8("abc", 10), "abc");
        assert_eq!(truncate_utf8("a\u{2713}b", 2), "a");
        let capped = truncate_utf8(&"\u{e9}".repeat(300), 256);
        assert_eq!(capped.len(), 256);
        assert!(capped.chars().all(|c| c == '\u{e9}'));
    }

    #[tokio::test]
    async fn commit_meta_rejects_malformed_shas_before_git() {
        let missing = std::path::Path::new("/nonexistent/noite-mirror");
        assert!(commit_meta_in(missing, "").await.is_none());
        assert!(commit_meta_in(missing, "short").await.is_none());
        assert!(commit_meta_in(missing, &"A".repeat(40)).await.is_none());
        assert!(commit_meta_in(missing, &"g".repeat(40)).await.is_none());
    }

    /// `/api/v1/projects/{id}/protection`: GET/PUT round-trips, accepts
    /// the snake_case `allowed_groups` alias, preserves groups when only
    /// `protected` changes, and gates writes on the project deploy scope.
    async fn caddy_admin_stub() -> String {
        let app = axum::Router::new()
            .route(
                "/edge/routes",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "generation": 1 })) })
                    .post(|| async { axum::Json(serde_json::json!({ "accepted": true })) }),
            )
            .route(
                "/edge/isr/purge",
                axum::routing::post(|| async { axum::Json(serde_json::json!({ "purged": 1 })) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind admin stub");
        let addr = listener.local_addr().expect("admin addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn project_protection_round_trip_and_scopes() {
        let url = caddy_admin_stub().await;
        let routes = std::env::temp_dir().join(format!(
            "noite-protection-routes-{}.json",
            crate::models::new_id()
        ));
        let routes_path = routes.to_string_lossy().into_owned();
        let harness = Harness::with_config(move |cfg| {
            cfg.caddy_admin_url = url;
            cfg.routes_path = routes_path;
        })
        .await;
        let pool = &harness.state.pool;
        let app = seed_app(pool, "prot", 30190).await;
        let deployer = scope_bearer(pool, &[Scope::ProjectRead, Scope::ProjectDeploy]).await;
        let reader = scope_bearer(pool, &[Scope::ProjectRead]).await;

        let (status, body) = http(
            &harness,
            "GET",
            &format!("/api/v1/projects/{}/protection", app.id),
            Some(&reader),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["protected"], serde_json::json!(false));
        assert_eq!(body["allowedGroups"], serde_json::json!([]));

        let (status, body) = http(
            &harness,
            "PUT",
            &format!("/api/v1/projects/{}/protection", app.id),
            Some(&deployer),
            Some(serde_json::json!({
                "protected": true,
                "allowed_groups": [" staff ", "ops", "staff"]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["protected"], serde_json::json!(true));
        assert_eq!(body["allowedGroups"], serde_json::json!(["staff", "ops"]));
        assert!(protection::get(pool, &app.id).await.unwrap().protected);

        // Changing only the flag keeps the stored group restriction.
        let (status, body) = http(
            &harness,
            "PUT",
            &format!("/api/v1/projects/{}/protection", app.id),
            Some(&deployer),
            Some(serde_json::json!({ "protected": false })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["protected"], serde_json::json!(false));
        assert_eq!(body["allowedGroups"], serde_json::json!(["staff", "ops"]));

        // A read-only grant cannot change protection; an invalid group id
        // is refused before writing.
        let (status, _) = http(
            &harness,
            "PUT",
            &format!("/api/v1/projects/{}/protection", app.id),
            Some(&reader),
            Some(serde_json::json!({ "protected": true })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = http(
            &harness,
            "PUT",
            &format!("/api/v1/projects/{}/protection", app.id),
            Some(&deployer),
            Some(serde_json::json!({ "allowedGroups": ["   "] })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        harness.finish().await;
        let _ = std::fs::remove_file(routes);
    }

    #[tokio::test]
    async fn project_protection_change_purges_edge_cache() {
        use std::sync::{Arc, Mutex};
        let purge_calls: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let routes_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let captured = Arc::clone(&purge_calls);
        let routes = Arc::clone(&routes_calls);
        let app = axum::Router::new()
            .route(
                "/edge/isr/purge",
                axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let captured = Arc::clone(&captured);
                    async move {
                        captured.lock().expect("purge lock").push(body);
                        axum::Json(serde_json::json!({ "purged": 1 }))
                    }
                }),
            )
            .route(
                "/edge/routes",
                axum::routing::post(move |axum::Json(_body): axum::Json<serde_json::Value>| {
                    let routes = Arc::clone(&routes);
                    async move {
                        routes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        axum::Json(serde_json::json!({ "accepted": true }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind admin stub");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let routes_file = std::env::temp_dir().join(format!(
            "noite-protection-purge-routes-{}.json",
            crate::models::new_id()
        ));
        let routes_path = routes_file.to_string_lossy().into_owned();
        let harness = Harness::with_config(move |cfg| {
            cfg.caddy_admin_url = url;
            cfg.routes_path = routes_path;
        })
        .await;
        let pool = &harness.state.pool;
        let app = seed_app(pool, "protpurge", 30192).await;
        let deployer = scope_bearer(pool, &[Scope::ProjectRead, Scope::ProjectDeploy]).await;
        let (status, body) = http(
            &harness,
            "PUT",
            &format!("/api/v1/projects/{}/protection", app.id),
            Some(&deployer),
            Some(serde_json::json!({ "protected": true })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(protection::get(pool, &app.id).await.unwrap().protected);
        {
            let calls = purge_calls.lock().expect("purge lock");
            assert_eq!(
                calls.len(),
                1,
                "protection change must purge the edge ISR cache"
            );
            assert_eq!(calls[0]["project_id"], serde_json::json!(app.id));
            assert_eq!(calls[0]["all"], serde_json::json!(true));
        }
        assert_eq!(routes_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        harness.finish().await;
        let _ = std::fs::remove_file(routes_file);
    }

    #[tokio::test]
    async fn project_protection_purge_failure_rolls_back_db() {
        let app = axum::Router::new()
            .route(
                "/edge/isr/purge",
                axum::routing::post(|| async { (StatusCode::BAD_GATEWAY, "purge failed") }),
            )
            .route(
                "/edge/routes",
                axum::routing::post(|| async {
                    axum::Json(serde_json::json!({ "accepted": true }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind admin stub");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let routes_file = std::env::temp_dir().join(format!(
            "noite-protection-purge-fail-routes-{}.json",
            crate::models::new_id()
        ));
        let routes_path = routes_file.to_string_lossy().into_owned();
        let harness = Harness::with_config(move |cfg| {
            cfg.caddy_admin_url = url;
            cfg.routes_path = routes_path;
        })
        .await;
        let pool = &harness.state.pool;
        let app = seed_app(pool, "protpurgefail", 30193).await;
        let deployer = scope_bearer(pool, &[Scope::ProjectRead, Scope::ProjectDeploy]).await;
        let (status, body) = http(
            &harness,
            "PUT",
            &format!("/api/v1/projects/{}/protection", app.id),
            Some(&deployer),
            Some(serde_json::json!({ "protected": true })),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert!(!protection::get(pool, &app.id).await.unwrap().protected);
        harness.finish().await;
        let _ = std::fs::remove_file(routes_file);
    }

    #[tokio::test]
    async fn project_protection_reports_failed_route_push() {
        let admin = axum::Router::new()
            .route(
                "/edge/isr/purge",
                axum::routing::post(|| async { axum::Json(serde_json::json!({ "purged": 0 })) }),
            )
            .route(
                "/edge/routes",
                axum::routing::get(|| async { axum::Json(serde_json::json!({ "generation": 1 })) })
                    .post(|| async {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            axum::Json(serde_json::json!({ "error": "refused" })),
                        )
                    }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind admin stub");
        let admin_url = format!("http://{}", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let _ = axum::serve(listener, admin).await;
        });
        let routes = std::env::temp_dir().join(format!(
            "noite-protection-fail-routes-{}.json",
            crate::models::new_id()
        ));
        let routes_path = routes.to_string_lossy().into_owned();
        let harness = Harness::with_config(move |cfg| {
            cfg.caddy_admin_url = admin_url;
            cfg.routes_path = routes_path;
        })
        .await;
        let pool = &harness.state.pool;
        let app = seed_app(pool, "protfail", 30191).await;
        let deployer = scope_bearer(pool, &[Scope::ProjectRead, Scope::ProjectDeploy]).await;
        let (status, body) = http(
            &harness,
            "PUT",
            &format!("/api/v1/projects/{}/protection", app.id),
            Some(&deployer),
            Some(serde_json::json!({ "protected": true })),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        // Fail closed: a failed edge purge/push rolls the DB change back so
        // the row and the edge never disagree.
        assert!(!protection::get(pool, &app.id).await.unwrap().protected);
        harness.finish().await;
        let _ = std::fs::remove_file(routes);
    }

    #[test]
    fn actor_display_strips_email_domains() {
        assert_eq!(actor_display("Ada"), Some("Ada".to_string()));
        assert_eq!(actor_display("ada@example.com"), Some("ada".to_string()));
        assert_eq!(actor_display("@example.com"), None);
        assert_eq!(actor_display("  "), None);
    }

    #[test]
    fn public_git_origin_follows_caddy_auto_https() {
        let mut cfg = crate::config::config_for_tests();
        cfg.base_domain = "noite.example".into();
        cfg.auto_https = false;
        cfg.http_port = 8080;
        assert_eq!(
            public_git_origin(&cfg),
            "http://git.noite.example:8080",
            "plaintext install advertises http://"
        );
        cfg.http_port = 80;
        assert_eq!(public_git_origin(&cfg), "http://git.noite.example");
        cfg.auto_https = true;
        cfg.https_port = 443;
        assert_eq!(public_git_origin(&cfg), "https://git.noite.example");
        cfg.https_port = 8443;
        assert_eq!(public_git_origin(&cfg), "https://git.noite.example:8443");
    }
}
