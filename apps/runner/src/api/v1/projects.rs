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

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, patch, post},
    Extension, Json, Router,
};
use serde::Deserialize;

use crate::api_error::ApiError;
use crate::authority::Access;
use crate::service::deployments::{
    DeploymentLog, ProjectSyncStatus, TargetAttempt, TriggerDeploymentBody, TriggerRollbackBody,
};
use crate::service::projects::internal;
use crate::service::projects::{
    CreateProjectBody, LastDeployment, PageRequest, PatchLabelsBody, Project, ProjectLabels,
    ProjectPage,
};
use crate::void::protection::{self, ProjectProtection};
use crate::AppState;

/// Route table for this module. The parent merges it into the combined
/// `/api/v1` router; it carries no auth of its own — the runner's scoped-grant
/// middleware places [`Access`] in `Extension` before these run.
pub fn router() -> Router<AppState> {
    use crate::api::v1::V1RouteExt;
    Router::new()
        .v1_route(
            "/projects",
            get(list_projects_handler).post(create_project_handler),
        )
        .v1_route(
            "/projects/{project_id}",
            get(get_project_handler).delete(delete_project_handler),
        )
        .v1_route(
            "/projects/{project_id}/labels",
            patch(patch_project_labels_handler),
        )
        .v1_route(
            "/projects/{project_id}/protection",
            get(get_protection_handler).put(put_protection_handler),
        )
        .v1_route(
            "/projects/{project_id}/deployments/{deployment_id}",
            get(deployment_status_handler),
        )
        .v1_route(
            "/projects/{project_id}/deployments/{deployment_id}/log",
            get(deployment_log_handler),
        )
        .v1_route(
            "/projects/{project_id}/deployments/{deployment_id}/cancel",
            post(cancel_deployment_handler),
        )
        .v1_route(
            "/projects/{project_id}/deployments",
            post(trigger_deployment_handler),
        )
        .v1_route(
            "/projects/{project_id}/rollback",
            post(rollback_target_handler),
        )
        .v1_route(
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
    let app = crate::service::projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        crate::service::deployments::require_project_deploy,
    )
    .await?;
    let row = crate::deployment_target::get_deployment(&state.pool, deployment.trim())
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::not_found("deployment not found"))?;
    let target = crate::deployment_target::get_target(&state.pool, &row.target_id)
        .await
        .map_err(internal)?
        .filter(|target| target.app_id == app.id)
        .ok_or_else(|| ApiError::not_found("deployment not found"))?;
    match super::super::void_platform::ops::cancel_attempt(state, access, &app, &target.id, &row)
        .await
    {
        Ok(super::super::void_platform::ops::CancelAttemptOutcome::Cancelled) => {
            crate::service::deployments::deployment_status(state, access, &app.id, &row.id).await
        }
        Ok(super::super::void_platform::ops::CancelAttemptOutcome::Refused { message, .. }) => {
            Err(ApiError::conflict_code("not_cancellable", message))
        }
        Err(e) => Err(internal(e)),
    }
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
    let app = crate::service::projects::resolve_scoped_project(
        &state.pool,
        &access,
        &project_id,
        crate::service::projects::require_project_read,
    )
    .await?;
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
    let app = crate::service::projects::resolve_scoped_project(
        &state.pool,
        &access,
        &project_id,
        crate::service::deployments::require_project_deploy,
    )
    .await?;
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
                crate::service::deployments::audit_mutation(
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
    crate::service::deployments::audit_mutation(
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
    crate::service::projects::list_projects(&state, &access, page)
        .await
        .map(Json)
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
    crate::service::projects::get_project(&state, &access, &project_id)
        .await
        .map(Json)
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
    let (project, created) =
        crate::service::projects::create_project(&state, &access, body).await?;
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
    crate::service::projects::patch_project_labels(&state, &access, &project_id, body)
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
    match crate::service::projects::delete_project(&state, &access, &project_id).await? {
        crate::service::projects::Deletion::Done => Ok(StatusCode::NO_CONTENT.into_response()),
        crate::service::projects::Deletion::InProgress => Ok((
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
    crate::service::deployments::deployment_status(&state, &access, &project_id, &deployment_id)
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
    crate::service::deployments::deployment_log(&state, &access, &project_id, &deployment_id)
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
    crate::service::deployments::trigger_deployment(&state, &access, &project_id, body)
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
    crate::service::deployments::rollback_target(&state, &access, &project_id, body)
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
    crate::service::deployments::project_sync_status(&state, &access, &project_id)
        .await
        .map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::{Resource, Scope};
    use crate::db::labels as project_labels;
    use crate::models::{AppStatus, DesiredState};
    use std::collections::BTreeMap;

    use crate::api::tests::Harness;
    use crate::authority::grants::{self, NewGrant};
    use crate::authority::{self};
    use crate::db;
    use crate::models::{new_id, DeployIntent, DeployStatus};
    use crate::service::projects::{ProjectRow, PutLimitsBody, WriteEmbargoBody};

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
        crate::service::projects::project_lookup(pool, &app.id)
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
        let first = crate::service::projects::paginate(projects.clone(), None, 1);
        assert_eq!(first.projects.len(), 1);
        assert_eq!(first.projects[0].slug, "a");
        let cursor = first.next_cursor.clone().expect("more remain");
        let second = crate::service::projects::paginate(projects.clone(), Some(&cursor), 10);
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
        let past_end = crate::service::projects::paginate(projects, Some("zzz"), 10);
        assert!(past_end.projects.is_empty());
        assert_eq!(past_end.next_cursor, None);
    }

    #[tokio::test]
    async fn project_lookup_trims_ids() {
        let pool = crate::db::connect("sqlite::memory:")
            .await
            .expect("memory db");
        let app = seed_app(&pool, "trimmed", 30010).await;
        let found = crate::service::projects::project_lookup(&pool, &format!("  {}  ", app.id))
            .await
            .expect("trims like the v1 reads");
        assert_eq!(found.id, app.id);
        let missing = crate::service::projects::project_lookup(&pool, "no-such-project").await;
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
        let first = crate::service::projects::list_projects(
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
        let second = crate::service::projects::list_projects(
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
        let third = crate::service::projects::list_projects(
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
        let page = crate::service::projects::list_projects(
            &harness.state,
            &scoped,
            PageRequest::default(),
        )
        .await
        .expect("scoped list");
        assert_eq!(slugs(&page), ["one"]);
        assert_eq!(page.next_cursor, None);
        // … and a cursor past its slug pages to an empty, terminal page.
        let past = crate::service::projects::list_projects(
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
        let page = crate::service::projects::list_projects(
            &harness.state,
            &targeted,
            PageRequest::default(),
        )
        .await
        .expect("target list");
        assert!(page.projects.is_empty());
        assert_eq!(page.next_cursor, None);
        // A grant without the read scope is refused before any row is touched.
        let deploy_only = grant_access(pool, &[Scope::ProjectDeploy], Resource::Instance).await;
        let denied = crate::service::projects::list_projects(
            &harness.state,
            &deploy_only,
            PageRequest::default(),
        )
        .await;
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
        let sibling =
            crate::service::projects::get_project(&harness.state, &scoped, &other.id).await;
        assert!(matches!(sibling, Err(ApiError::Forbidden(_))));
        // … and a row that does not exist reads the same 403, never a 404
        // oracle.
        let missing =
            crate::service::projects::get_project(&harness.state, &scoped, "no-such-project").await;
        assert!(matches!(missing, Err(ApiError::Forbidden(_))));
        // An instance grant passes scope, so a missing row is a 404.
        let instance = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        let gone =
            crate::service::projects::get_project(&harness.state, &instance, "no-such-project")
                .await;
        assert!(matches!(gone, Err(ApiError::NotFound(_))));
        let found = crate::service::projects::get_project(&harness.state, &instance, &other.id)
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
        let live = crate::service::projects::get_project(&harness.state, &access, &running.id)
            .await
            .expect("running reads");
        assert_eq!(live.serving_sha.as_deref(), Some("abc1234"));
        let stopped = crate::service::projects::get_project(&harness.state, &access, &parked.id)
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
        let value = serde_json::to_value(crate::service::projects::project_from_row(
            &row,
            BTreeMap::new(),
        ))
        .expect("serializes");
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
        let parked_value = serde_json::to_value(crate::service::projects::project_from_row(
            &parked,
            BTreeMap::new(),
        ))
        .expect("serializes");
        assert!(parked_value.get("servingSha").is_none());
        let attempt_value = serde_json::to_value(crate::service::deployments::attempt_from_row(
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
            let project = crate::service::projects::get_project(&harness.state, &access, &app.id)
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
        let project = crate::service::projects::get_project(&cloud.state, &cloud_access, &app.id)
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
        let queued = crate::service::deployments::trigger_deployment(
            &harness.state,
            &deployer,
            &app.id,
            trigger_body(SHA_A),
        )
        .await
        .expect("trigger");
        let reader = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        let status = crate::service::deployments::deployment_status(
            &harness.state,
            &reader,
            &app.id,
            &queued.id,
        )
        .await
        .expect("own attempt reads");
        assert_eq!(status.sha, SHA_A);
        assert_eq!(status.status, "queued");
        assert_eq!(status.source_ref, "production");
        assert_eq!(status.project_id, app.id);
        // Still queued: no close reason, so the outcome line is empty.
        let log = crate::service::deployments::deployment_log(
            &harness.state,
            &reader,
            &app.id,
            &queued.id,
        )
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
        let log = crate::service::deployments::deployment_log(
            &harness.state,
            &reader,
            &app.id,
            &queued.id,
        )
        .await
        .expect("failed outcome line reads");
        assert_eq!(log.status, "failed");
        assert!(log.log.contains("build boom"), "got {:?}", log.log);
        // Another project's id does not resolve it (ownership binds app_id).
        let cross = crate::service::deployments::deployment_status(
            &harness.state,
            &reader,
            &other.id,
            &queued.id,
        )
        .await;
        assert!(matches!(cross, Err(ApiError::NotFound(_))));
        // Unknown ids 404.
        let missing = crate::service::deployments::deployment_status(
            &harness.state,
            &reader,
            &app.id,
            "no-such-deploy",
        )
        .await;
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
        let preview_status = crate::service::deployments::deployment_status(
            &harness.state,
            &reader,
            &app.id,
            &preview_id,
        )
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
        crate::db::ensure_boot_schema(pool)
            .await
            .expect("boot schema");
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
        let status = crate::service::deployments::deployment_status(
            &harness.state,
            &reader,
            &app.id,
            &v1.id,
        )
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
        let log =
            crate::service::deployments::deployment_log(&harness.state, &reader, &app.id, &v1.id)
                .await
                .expect("v1 log reads");
        assert_eq!(log.project_id, app.id);
        assert_eq!(log.deployment_id, v1.id);
        assert_eq!(log.status, "success");
        assert!(log.log.contains("all good"), "got {:?}", log.log);
        // The sibling project cannot observe it: no cross-project oracle.
        let cross = crate::service::deployments::deployment_status(
            &harness.state,
            &reader,
            &other.id,
            &v1.id,
        )
        .await;
        assert!(matches!(cross, Err(ApiError::NotFound(_))));
        let cross_log =
            crate::service::deployments::deployment_log(&harness.state, &reader, &other.id, &v1.id)
                .await;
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
        let denied = crate::service::deployments::deployment_status(
            &harness.state,
            &scoped,
            &app.id,
            &v1.id,
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))));
        let denied_log =
            crate::service::deployments::deployment_log(&harness.state, &scoped, &app.id, &v1.id)
                .await;
        assert!(matches!(denied_log, Err(ApiError::Forbidden(_))));
        // A trigger's attempt id round-trips with the attempt vocabulary.
        // While queued it reads empty: the older same-SHA row's log never
        // leaks into a run that has not started.
        let deployer = deploy_access(pool).await;
        let queued = crate::service::deployments::trigger_deployment(
            &harness.state,
            &deployer,
            &app.id,
            trigger_body(SHA_A),
        )
        .await
        .expect("trigger");
        let back = crate::service::deployments::deployment_status(
            &harness.state,
            &reader,
            &app.id,
            &queued.id,
        )
        .await
        .expect("attempt reads");
        assert_eq!(back.id, queued.id);
        assert_eq!(back.status, "queued");
        let mapped = crate::service::deployments::deployment_log(
            &harness.state,
            &reader,
            &app.id,
            &queued.id,
        )
        .await
        .expect("mapped log reads");
        assert_eq!(mapped.deployment_id, queued.id);
        assert_eq!(mapped.status, "queued");
        assert!(mapped.log.is_empty(), "got {:?}", mapped.log);
        // The v1 row borrows no coordinates: no attempt drove it, so it
        // reports the production target at generation zero — not the queued
        // same-SHA attempt's generation.
        let pointed = crate::service::deployments::deployment_status(
            &harness.state,
            &reader,
            &app.id,
            &v1.id,
        )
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
        crate::db::ensure_boot_schema(pool)
            .await
            .expect("boot schema");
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
        let queued = crate::service::deployments::trigger_deployment(
            &harness.state,
            &deployer,
            &app.id,
            trigger_body(SHA_A),
        )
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
        let log = crate::service::deployments::deployment_log(
            &harness.state,
            &reader,
            &app.id,
            &queued.id,
        )
        .await
        .expect("failed log reads");
        assert_eq!(log.status, "failed");
        assert!(log.log.contains("build boom"), "got {:?}", log.log);
        assert!(!log.log.contains("all good"), "got {:?}", log.log);
        // The older row still serves its own log under its own id.
        let own =
            crate::service::deployments::deployment_log(&harness.state, &reader, &app.id, &v1.id)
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
        crate::db::ensure_boot_schema(pool)
            .await
            .expect("boot schema");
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
        let queued = crate::service::deployments::deployment_log(
            &harness.state,
            &reader,
            &app.id,
            &attempt_id,
        )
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
        let log = crate::service::deployments::deployment_log(
            &harness.state,
            &reader,
            &app.id,
            &attempt_id,
        )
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
        let failed = crate::service::deployments::deployment_log(
            &harness.state,
            &reader,
            &app.id,
            &attempt_id,
        )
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
        crate::db::ensure_boot_schema(pool)
            .await
            .expect("boot schema");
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
        let first = crate::service::deployments::trigger_deployment(
            &harness.state,
            &deployer,
            &app.id,
            trigger_body(SHA_A),
        )
        .await
        .expect("first trigger");
        // Undriven: generation zero, no borrowed coordinates.
        let unlinked = crate::service::deployments::deployment_status(
            &harness.state,
            &reader,
            &app.id,
            &v1.id,
        )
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
        let pointed = crate::service::deployments::deployment_status(
            &harness.state,
            &reader,
            &app.id,
            &v1.id,
        )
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
        let second = crate::service::deployments::trigger_deployment(
            &harness.state,
            &deployer,
            &app.id,
            trigger_body(SHA_A),
        )
        .await
        .expect("second trigger");
        assert_ne!(second.id, first.id);
        let steady = crate::service::deployments::deployment_status(
            &harness.state,
            &reader,
            &app.id,
            &v1.id,
        )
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
        crate::db::ensure_boot_schema(pool)
            .await
            .expect("boot schema");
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
        let status = crate::service::deployments::deployment_status(
            &harness.state,
            &reader,
            &app.id,
            &v1.id,
        )
        .await
        .expect("sha-less status reads");
        assert_eq!(status.id, v1.id);
        assert_eq!(status.sha, "");
        assert_eq!(status.status, "queued");
        assert_eq!(status.generation, 0);
        let log =
            crate::service::deployments::deployment_log(&harness.state, &reader, &app.id, &v1.id)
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
        crate::db::ensure_boot_schema(pool)
            .await
            .expect("boot schema");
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
        let status = crate::service::deployments::deployment_status(
            &harness.state,
            &reader,
            &app.id,
            &v1.id,
        )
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
        crate::db::ensure_boot_schema(pool)
            .await
            .expect("boot schema");
        let app = seed_app(pool, "failonce", 30140).await;
        let reader = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        let deployer = deploy_access(pool).await;
        let queued = crate::service::deployments::trigger_deployment(
            &harness.state,
            &deployer,
            &app.id,
            trigger_body(SHA_A),
        )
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
        let log = crate::service::deployments::deployment_log(
            &harness.state,
            &reader,
            &app.id,
            &queued.id,
        )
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
        crate::db::ensure_boot_schema(pool)
            .await
            .expect("boot schema");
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
        let status = crate::service::deployments::deployment_status(
            &harness.state,
            &reader,
            &app.id,
            &preview,
        )
        .await;
        assert!(matches!(status, Err(ApiError::NotFound(_))));
        let log =
            crate::service::deployments::deployment_log(&harness.state, &reader, &app.id, &preview)
                .await;
        assert!(matches!(log, Err(ApiError::NotFound(_))));
        let missing = crate::service::deployments::deployment_status(
            &harness.state,
            &reader,
            &app.id,
            "no-such-deploy",
        )
        .await;
        assert!(matches!(missing, Err(ApiError::NotFound(_))));
        let missing_log = crate::service::deployments::deployment_log(
            &harness.state,
            &reader,
            &app.id,
            "no-such-deploy",
        )
        .await;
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
        let first = crate::service::deployments::trigger_deployment(
            &harness.state,
            &access,
            &app.id,
            trigger_body(SHA_A),
        )
        .await
        .expect("trigger");
        assert_eq!(first.sha, SHA_A);
        assert_eq!(first.status, "queued");
        assert_eq!(first.source_ref, "production");
        // Same SHA while in flight: no new generation, same attempt.
        let second = crate::service::deployments::trigger_deployment(
            &harness.state,
            &access,
            &app.id,
            trigger_body(SHA_A),
        )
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
        let third = crate::service::deployments::trigger_deployment(
            &harness.state,
            &access,
            &app.id,
            keyed.clone(),
        )
        .await
        .expect("keyed trigger");
        assert_ne!(third.id, first.id);
        let retried = crate::service::deployments::trigger_deployment(
            &harness.state,
            &access,
            &app.id,
            keyed,
        )
        .await
        .expect("idempotent retry");
        assert_eq!(retried.id, third.id);
        // Malformed SHAs and intents fail before anything queues.
        assert!(matches!(
            crate::service::deployments::trigger_deployment(
                &harness.state,
                &access,
                &app.id,
                trigger_body("short")
            )
            .await,
            Err(ApiError::BadRequest(_))
        ));
        assert!(matches!(
            crate::service::deployments::trigger_deployment(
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
            crate::service::deployments::trigger_deployment(
                &harness.state,
                &reader,
                &app.id,
                trigger_body(SHA_A)
            )
            .await,
            Err(ApiError::Forbidden(_))
        ));
        // Unknown projects 404 (after the scope check, like the reads).
        assert!(matches!(
            crate::service::deployments::trigger_deployment(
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
        crate::db::ensure_boot_schema(pool)
            .await
            .expect("boot schema");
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
        let rolled = crate::service::deployments::rollback_target(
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
            crate::service::deployments::trigger_deployment(
                &harness.state,
                &access,
                &app.id,
                trigger_body(SHA_A)
            )
            .await,
            Err(ApiError::Conflict(_))
        ));
        // Rolling back to the serving SHA itself is a no-op conflict.
        assert!(matches!(
            crate::service::deployments::rollback_target(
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
        crate::db::ensure_boot_schema(pool)
            .await
            .expect("boot schema");
        // `project_sync_status` also reads the reconciler's observation row
        // and the delivery pending set: the boot function covers all three.
        let app = seed_app(pool, "syncstat", 30114).await;
        let reader = grant_access(pool, &[Scope::ProjectRead], Resource::Instance).await;
        let status =
            crate::service::deployments::project_sync_status(&harness.state, &reader, &app.id)
                .await
                .expect("status");
        assert_eq!(status.project_id, app.id);
        assert_eq!(status.last_observed_at, None);
        assert_eq!(status.pending_deliveries, 0);
        assert_eq!(status.serving_sha, None);
        assert_eq!(status.current_generation, 0);
        // After a trigger the pointers move with the target.
        let deployer = deploy_access(pool).await;
        crate::service::deployments::trigger_deployment(
            &harness.state,
            &deployer,
            &app.id,
            trigger_body(SHA_A),
        )
        .await
        .expect("trigger");
        let moved =
            crate::service::deployments::project_sync_status(&harness.state, &reader, &app.id)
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
        let attempts = crate::service::projects::test_hooks::attempt_started(key);
        let gate = crate::service::projects::test_hooks::install_finalize_gate(key);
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
        let attempts = crate::service::projects::test_hooks::attempt_started(key);
        let gate = crate::service::projects::test_hooks::install_start_gate(key);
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
        let policy = crate::service::projects::normalize_initial_policy(
            None,
            Some(&PutLimitsBody::default()),
        );
        let body_hash = crate::service::projects::create_body_hash(
            "policy-heal",
            "Policy Heal",
            &labels,
            &policy,
        );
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
        let (project, created) = crate::service::projects::compensate_failed_finalize(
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
        let policy =
            crate::service::projects::normalize_initial_policy(Some("held"), Some(&limits));
        let body_hash = crate::service::projects::create_body_hash(
            "policy-orphan",
            "Policy Orphan",
            &labels,
            &policy,
        );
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
        let attempts = crate::service::projects::test_hooks::attempt_started(key);
        let gate = crate::service::projects::test_hooks::install_finalize_gate(key);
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
        let attempts = crate::service::projects::test_hooks::attempt_started(key);
        let gate = crate::service::projects::test_hooks::install_finalize_gate(key);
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
        let attempts = crate::service::projects::test_hooks::attempt_started(key);
        let gate = crate::service::projects::test_hooks::install_finalize_gate(key);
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
        let attempts = crate::service::projects::test_hooks::attempt_started(key);
        let gate = crate::service::projects::test_hooks::install_finalize_gate(key);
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
        let attempts = crate::service::projects::test_hooks::attempt_started(key);
        let gate = crate::service::projects::test_hooks::install_finalize_gate(key);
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
        let policy = crate::service::projects::normalize_initial_policy(Some("held"), None);
        let body_hash = crate::service::projects::create_body_hash_for(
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
        let gate = crate::service::projects::test_hooks::install_finalize_gate(key);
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
        assert_eq!(crate::service::deployments::truncate_utf8("abc", 10), "abc");
        assert_eq!(
            crate::service::deployments::truncate_utf8("a\u{2713}b", 2),
            "a"
        );
        let capped = crate::service::deployments::truncate_utf8(&"\u{e9}".repeat(300), 256);
        assert_eq!(capped.len(), 256);
        assert!(capped.chars().all(|c| c == '\u{e9}'));
    }

    #[tokio::test]
    async fn commit_meta_rejects_malformed_shas_before_git() {
        let missing = std::path::Path::new("/nonexistent/noite-mirror");
        assert!(crate::service::deployments::commit_meta_in(missing, "")
            .await
            .is_none());
        assert!(
            crate::service::deployments::commit_meta_in(missing, "short")
                .await
                .is_none()
        );
        assert!(
            crate::service::deployments::commit_meta_in(missing, &"A".repeat(40))
                .await
                .is_none()
        );
        assert!(
            crate::service::deployments::commit_meta_in(missing, &"g".repeat(40))
                .await
                .is_none()
        );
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
        assert_eq!(
            crate::service::deployments::actor_display("Ada"),
            Some("Ada".to_string())
        );
        assert_eq!(
            crate::service::deployments::actor_display("ada@example.com"),
            Some("ada".to_string())
        );
        assert_eq!(
            crate::service::deployments::actor_display("@example.com"),
            None
        );
        assert_eq!(crate::service::deployments::actor_display("  "), None);
    }

    #[test]
    fn public_git_origin_follows_caddy_auto_https() {
        let mut cfg = crate::config::config_for_tests();
        cfg.base_domain = "noite.example".into();
        cfg.auto_https = false;
        cfg.http_port = 8080;
        assert_eq!(
            crate::service::projects::public_git_origin(&cfg),
            "http://git.noite.example:8080",
            "plaintext install advertises http://"
        );
        cfg.http_port = 80;
        assert_eq!(
            crate::service::projects::public_git_origin(&cfg),
            "http://git.noite.example"
        );
        cfg.auto_https = true;
        cfg.https_port = 443;
        assert_eq!(
            crate::service::projects::public_git_origin(&cfg),
            "https://git.noite.example"
        );
        cfg.https_port = 8443;
        assert_eq!(
            crate::service::projects::public_git_origin(&cfg),
            "https://git.noite.example:8443"
        );
    }

    async fn audit_count(pool: &sqlx::SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
            .fetch_one(pool)
            .await
            .expect("count audit")
    }

    /// Moves when another connection writes, so every read uses `conn`.
    async fn data_version(conn: &mut sqlx::SqliteConnection) -> i64 {
        sqlx::query_scalar("PRAGMA data_version")
            .fetch_one(conn)
            .await
            .expect("data version")
    }

    /// A label patch that changes nothing writes nothing: no label UPDATE,
    /// no audit row, no `data_version` bump — while answering exactly as a
    /// write would. A real change writes all three.
    #[tokio::test]
    async fn noop_label_patch_writes_nothing() {
        let h = Harness::new().await;
        let access = grant_access(
            &h.state.pool,
            &[Scope::InstanceProjects],
            Resource::Instance,
        )
        .await;
        let app = seed_app(&h.state.pool, "noop-labels", 30510).await;

        let mut set = BTreeMap::new();
        set.insert("outer.owner".to_string(), "u-1".to_string());
        let body = crate::service::projects::PatchLabelsBody {
            set: set.clone(),
            unset: Vec::new(),
        };
        let first =
            crate::service::projects::patch_project_labels(&h.state, &access, &app.id, body)
                .await
                .expect("initial patch");
        assert_eq!(first.labels, set);

        let mut watcher = h.state.pool.acquire().await.expect("watcher");
        let version = data_version(&mut watcher).await;
        let audits = audit_count(&h.state.pool).await;
        // Same patch again: identical map, zero writes.
        let repeat = crate::service::projects::patch_project_labels(
            &h.state,
            &access,
            &app.id,
            crate::service::projects::PatchLabelsBody {
                set: set.clone(),
                unset: Vec::new(),
            },
        )
        .await
        .expect("repeat patch");
        assert_eq!(repeat.labels, set);
        assert_eq!(data_version(&mut watcher).await, version);
        assert_eq!(audit_count(&h.state.pool).await, audits);
        // Unsetting an unknown key: identical map, zero writes.
        let unset_missing = crate::service::projects::patch_project_labels(
            &h.state,
            &access,
            &app.id,
            crate::service::projects::PatchLabelsBody {
                set: BTreeMap::new(),
                unset: vec!["no.such".to_string()],
            },
        )
        .await
        .expect("unset missing");
        assert_eq!(unset_missing.labels, set);
        assert_eq!(data_version(&mut watcher).await, version);
        assert_eq!(audit_count(&h.state.pool).await, audits);
        // A real change writes: version moves and one audit row lands.
        let mut changed = BTreeMap::new();
        changed.insert("outer.owner".to_string(), "u-2".to_string());
        let updated = crate::service::projects::patch_project_labels(
            &h.state,
            &access,
            &app.id,
            crate::service::projects::PatchLabelsBody {
                set: changed.clone(),
                unset: Vec::new(),
            },
        )
        .await
        .expect("changed patch");
        assert_eq!(updated.labels, changed);
        assert!(data_version(&mut watcher).await > version);
        assert_eq!(audit_count(&h.state.pool).await, audits + 1);
    }
}
