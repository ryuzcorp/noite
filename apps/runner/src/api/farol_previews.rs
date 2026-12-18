//! Native-git preview lifecycle (stack spec §10): `POST
//! /api/v1/projects/{project_id}/previews` creates (idempotently) the unified
//! preview target for one `(project_id, source_ref)` and queues a deploy of
//! the ref's current tip; `DELETE .../previews/{target_id}` tears the target
//! down; reads ride the existing targets route plus one detail read carrying
//! the flat hostname (§5.3). Scope is `project:preview` for both mutations;
//! the detail read additionally admits `project:read` (and target-scoped
//! preview grants naming the target). Refs resolve from the local push
//! mirror, so native-git branches need no GitHub attachment; the queued
//! attempt then flows through the same reconcile/deploy path as GitHub
//! previews (per-target `envs/` fleet isolation, seed, and teardown).

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::api_error::ApiError;
use crate::authority::{Access, Scope};
use crate::deployment_target::{AdvanceOutcome, TargetIntent};
use crate::AppState;

use super::farol_ops::TargetSummary;
use super::farol_projects::TargetAttempt;

/// POST body: what to preview — a branch as `refs/heads/<branch>` or a bare
/// branch name (`main` for `refs/heads/main`), or a draft as
/// `refs/drafts/<id>` (the stack-spec commit → draft → preview build path).
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CreatePreviewBody {
    pub source_ref: String,
}

/// One preview target plus the deploy the create queued (or coalesced onto)
/// and the flat hostnames the preview serves once the attempt activates.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    pub target: TargetSummary,
    pub deployment: TargetAttempt,
    /// Canonical flat hostname URL (`https://<label>.<base>`).
    pub url: String,
    /// One URL per tenant base; `url` is the first.
    pub urls: Vec<String>,
}

/// One preview target with its flat hostnames, without queueing anything.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PreviewDetail {
    pub target: TargetSummary,
    /// Canonical flat hostname URL (`https://<label>.<base>`).
    pub url: String,
    /// One URL per tenant base; `url` is the first.
    pub urls: Vec<String>,
}

/// `DELETE .../previews/{target_id}` outcome, for the MCP delete tool (the
/// REST route answers 204 with no body).
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PreviewDeleted {
    pub target_id: String,
    pub deleted: bool,
}

fn require_project_preview(access: &Access, project_id: &str) -> Result<(), ApiError> {
    if access.allows(Scope::ProjectPreview, Some(project_id), None) {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "grant cannot manage previews of this project",
        ))
    }
}

fn can_read_preview(access: &Access, project_id: &str, target_id: &str) -> bool {
    access.allows(Scope::ProjectRead, Some(project_id), None)
        || access.allows(Scope::ProjectPreview, Some(project_id), None)
        || access.allows(Scope::ProjectPreview, Some(project_id), Some(target_id))
}

fn can_delete_preview(access: &Access, project_id: &str, target_id: &str) -> bool {
    access.allows(Scope::ProjectPreview, Some(project_id), None)
        || access.allows(Scope::ProjectPreview, Some(project_id), Some(target_id))
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct TargetRow {
    id: String,
    app_id: String,
    kind: String,
    source_ref: String,
    desired_sha: Option<String>,
    current_generation: i64,
    serving_sha: Option<String>,
    serving_deployment_id: Option<String>,
    pinned_sha: Option<String>,
    pinned_reason: Option<String>,
    created_at: String,
    updated_at: String,
    last_status: Option<String>,
    last_deployment_id: Option<String>,
}

async fn target_summary(
    pool: &sqlx::SqlitePool,
    project_id: &str,
    target_id: &str,
) -> Result<TargetSummary, ApiError> {
    let row: Option<TargetRow> = sqlx::query_as(
        "SELECT t.id, t.app_id, t.kind, t.source_ref, t.desired_sha, \
         t.current_generation, t.serving_sha, t.serving_deployment_id, \
         t.pinned_sha, t.pinned_reason, t.created_at, t.updated_at, \
         (SELECT d.status FROM target_deployment d WHERE d.target_id = t.id \
          ORDER BY d.created_at DESC, d.id DESC LIMIT 1) AS last_status, \
         (SELECT d.id FROM target_deployment d WHERE d.target_id = t.id \
          ORDER BY d.created_at DESC, d.id DESC LIMIT 1) AS last_deployment_id \
         FROM deployment_target t WHERE t.id = ? AND t.app_id = ?",
    )
    .bind(target_id)
    .bind(project_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    let row = row.ok_or_else(|| ApiError::not_found("preview target not found"))?;
    Ok(TargetSummary {
        id: row.id,
        project_id: row.app_id,
        kind: row.kind,
        source_ref: row.source_ref,
        desired_sha: row.desired_sha,
        serving_sha: row.serving_sha,
        serving_deployment_id: row.serving_deployment_id,
        current_generation: row.current_generation,
        pinned_sha: row.pinned_sha,
        pinned_reason: row.pinned_reason,
        last_status: row.last_status,
        last_deployment_id: row.last_deployment_id,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

fn preview_urls(
    slug: &str,
    project_id: &str,
    source_ref: &str,
    bases: &[String],
) -> (String, Vec<String>) {
    let urls: Vec<String> = bases
        .iter()
        .map(|base| {
            format!(
                "https://{}",
                crate::host::preview_auth::flat_preview_hostname(
                    slug, project_id, source_ref, base
                )
            )
        })
        .collect();
    let url = urls.first().cloned().unwrap_or_default();
    (url, urls)
}

/// Best-effort mutation audit: a failure to append never fails the mutation
/// itself, it only logs.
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
        tracing::warn!(%e, action, "preview mutation audit write failed");
    }
}

/// Normalize the create body to a `(label_seed, source_ref)` pair: a bare
/// branch name gains the `refs/heads/` prefix. `production` and `main` (bare
/// or full) are refused — production deploys keep their own endpoint and own
/// `refs/heads/main`. A draft arrives as its full `refs/drafts/<id>` ref and
/// keeps it; the label seeds from `draft-<id>` so the flat hostname names
/// the draft, not a branch.
fn normalize_branch(raw: &str) -> Result<(String, String), ApiError> {
    let trimmed = raw.trim();
    if let Some(id) = trimmed.strip_prefix(crate::host::git_http::DRAFT_REF_PREFIX) {
        if !crate::host::forge::valid_draft_id(id) {
            return Err(ApiError::bad(format!("invalid draft ref {trimmed:?}")));
        }
        return Ok((format!("draft-{id}"), trimmed.to_string()));
    }
    let branch = trimmed
        .strip_prefix("refs/heads/")
        .unwrap_or(trimmed)
        .to_string();
    if branch == "main" {
        return Err(ApiError::bad(
            "sourceRef must not be main (production owns refs/heads/main)",
        ));
    }
    match crate::host::reconcile::branch_source_ref(&branch) {
        Some(source_ref) => Ok((branch, source_ref)),
        None => Err(ApiError::bad(
            "sourceRef must be a branch name (refs/heads/<branch>) or a draft ref (refs/drafts/<id>); production is not a preview",
        )),
    }
}

/// Find-or-create the preview's environment row — the deploy driver drops
/// preview attempts with no environment (`prepare_attempt` maps the target's
/// `source_ref` through `get_environment_by_ref`), so the target advance
/// below only means something once this row exists. Same shape as the v1
/// environment create (caps, claimed ports, unique label, edge route push),
/// minus its legacy-path deploy spawn: the unified target advance drives.
async fn ensure_preview_environment(
    state: &AppState,
    access: &Access,
    app_id: &str,
    slug: &str,
    branch: &str,
    source_ref: &str,
) -> Result<crate::models::Environment, ApiError> {
    if let Some(env) = crate::db::get_environment_by_ref(&state.pool, app_id, source_ref)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        return Ok(env);
    }
    let ports = crate::db::alloc::claim_ports_in(
        &state.pool,
        state.config.fleet_port_min,
        state.config.fleet_port_max,
    )
    .await
    .map_err(|e| match e {
        crate::db::alloc::AllocError::Exhausted { .. } => ApiError::conflict(format!(
            "fleet port range {}-{} exhausted; raise NOITE_FLEET_PORTS",
            state.config.fleet_port_min, state.config.fleet_port_max
        )),
        other => ApiError::internal(other.to_string()),
    })?;
    // Re-check under the port claim: two concurrent creates for the same ref
    // both miss the lookup above, but the claim serializes them, so the
    // second sees the first's row here instead of minting a duplicate whose
    // ports and `envs/` prefix would leak (only the newest row is torn down).
    if let Some(env) = crate::db::get_environment_by_ref(&state.pool, app_id, source_ref)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        return Ok(env);
    }
    let label = crate::host::env_label::unique_label(
        &crate::host::env_label::sanitize_label(branch),
        &crate::service::environments::taken_labels(state, app_id).await?,
    );
    let env = crate::db::create_environment(
        &state.pool,
        &state.config,
        crate::db::NewEnvironment {
            app_id,
            slug,
            label: &label,
            kind: crate::models::EnvironmentKind::Branch,
            git_ref: source_ref,
            created_by: &access.principal_id,
            listen: ports.listen,
            internal: ports.internal,
        },
    )
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    drop(ports);
    // The new site has to exist before the fleet does, so the first request
    // reaches a route instead of the app's wildcard fallback.
    if let Err(e) = crate::host::edge_table::push_routes(&state.pool, &state.config).await {
        tracing::warn!(error = %format!("{e:#}"), "caddy rewrite after preview environment create");
    }
    Ok(env)
}

/// MCP/HTTP shared mutation: provision (idempotently) the preview's
/// environment row, get-or-create the unified preview target for
/// `(project, source_ref)`, and queue a deploy of the ref's current tip.
/// Needs `project:preview` on the project. The ref is resolved before any
/// row is created, so unknown refs leave no orphan targets behind; repeating
/// the same ref returns the same target and coalesces onto the in-flight
/// attempt.
pub async fn create_preview(
    state: &AppState,
    access: &Access,
    project: &str,
    source_ref: &str,
) -> Result<Preview, ApiError> {
    use crate::deployment_target::{
        advance_desired, ensure_preview_target, get_deployment, open_deployment,
    };
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        require_project_preview,
    )
    .await?;
    let (branch, source_ref) = normalize_branch(source_ref)?;
    // Idempotent first: re-creating an existing preview reports the queued
    // tip even at the cap — a 409 here would wedge redeploys of a preview
    // that already exists. Caps gate only genuinely new rows.
    let existing = crate::db::get_environment_by_ref(&state.pool, &app.id, &source_ref)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if existing.is_none() {
        // Caps before git: a user at the environment limit hears that rather
        // than "no such branch".
        crate::service::environments::check_caps(state, &app.id).await?;
    }
    if existing.is_none() {
        // A flat hostname taken by a tenant slug host or a verified custom
        // domain serves the tenant on the edge — the preview row would keep
        // the host but lose it, and a grant bounce could land on the tenant.
        // Refuse before any row exists (re-creating an existing preview
        // stays idempotent: the collision postdates the row there, and the
        // resolvers already skip the lost host).
        for base in state.config.tenant_bases() {
            let flat = crate::host::preview_auth::flat_preview_hostname(
                &app.slug,
                &app.id,
                &source_ref,
                &base,
            );
            let taken = crate::host::preview_auth::flat_host_shadowed(
                &state.pool,
                &state.config.tenant_bases(),
                &flat,
            )
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
            if taken {
                return Err(ApiError::conflict(format!(
                    "preview hostname {flat} is taken by an existing site (app slug or custom domain); rename the app or remove the domain first"
                )));
            }
        }
    }
    // Native-git tip, manifest-exact: the ref must exist before any row does.
    // A ref nobody pushed is a 404, never an invented SHA. Drafts resolve
    // through the v2 draft-aware resolver (invalid ids are a 400, never a
    // probe); branches keep the caller-side resolver, which refuses the
    // runner's hidden namespaces.
    let bare = crate::host::forge::read_mirror(state, &app.slug)
        .await
        .map_err(|e| ApiError::internal(format!("preview mirror unavailable: {e:#}")))?;
    let sha = crate::host::forge::resolve_api_ref(&bare, &source_ref)
        .await
        .map_err(|e| {
            let msg = format!("{e:#}");
            if msg.contains("not found") {
                ApiError::not_found(
                    "unknown ref (push the branch to the project's git remote first)",
                )
            } else {
                ApiError::bad(msg)
            }
        })?;
    // The driver's preview gate: no environment row, no deploy.
    ensure_preview_environment(state, access, &app.id, &app.slug, &branch, &source_ref).await?;
    crate::deployment_target::store::apply_schema(&state.pool)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let target = ensure_preview_target(&state.pool, &app.id, &source_ref)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let outcome = advance_desired(&state.pool, &target.id, &sha, TargetIntent::Deploy)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let (row, outcome_word) = match outcome {
        AdvanceOutcome::Advanced {
            deployment_id,
            generation: _,
        } => (
            get_deployment(&state.pool, &deployment_id)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
                .ok_or_else(|| ApiError::internal("queued preview attempt vanished"))?,
            "ok",
        ),
        AdvanceOutcome::CoalescedSameSha { generation } => (
            open_deployment(&state.pool, &target.id, generation)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
                .ok_or_else(|| ApiError::internal("coalesced preview attempt vanished"))?,
            "coalesced",
        ),
        AdvanceOutcome::RefusedPinned { pinned_sha } => {
            audit_mutation(
                &state.pool,
                access,
                "preview.create",
                &app.id,
                Some(&target.id),
                Some(&sha),
                "refused",
            )
            .await;
            return Err(ApiError::conflict(format!(
                "preview target is pinned{}; resume it or push a newer sha",
                pinned_sha
                    .map(|s| format!(" (pinned: {s})"))
                    .unwrap_or_default(),
            )));
        }
        // Unreachable through the superseding entry point (only the upload
        // path refuses in-flight); a conflict is the truthful shape if it
        // ever fires.
        AdvanceOutcome::RefusedInFlight { .. } => {
            audit_mutation(
                &state.pool,
                access,
                "preview.create",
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
        "preview.create",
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
            tracing::warn!(error = %e, "preview deployment actor record failed");
        }
    }
    let summary = target_summary(&state.pool, &app.id, &target.id).await?;
    let (url, urls) = preview_urls(
        &app.slug,
        &app.id,
        &source_ref,
        &state.config.tenant_bases(),
    );
    let deployment = TargetAttempt {
        id: row.id,
        project_id: app.id.clone(),
        target_id: Some(row.target_id),
        source_ref: source_ref.clone(),
        generation: row.generation,
        sha: row.sha,
        intent: row.intent.as_str().to_string(),
        status: row.status.as_str().to_string(),
        error: row.error,
        created_at: row.created_at,
        updated_at: row.updated_at,
        commit_message: None,
        commit_author: None,
        actor: None,
        finished_at: None,
    };
    let mut attempts = [deployment];
    super::farol_projects::enrich_attempts(state, &app, access, &mut attempts).await?;
    let deployment = attempts.into_iter().next().expect("one preview attempt");
    Ok(Preview {
        target: summary,
        deployment,
        url,
        urls,
    })
}

/// MCP/HTTP shared read: one preview target with its flat hostnames.
/// Admits `project:read`, `project:preview`, or a target-scoped preview
/// grant naming the target. A missing row and a row owned by another
/// project both read as 404.
pub async fn get_preview(
    state: &AppState,
    access: &Access,
    project: &str,
    target_id: &str,
) -> Result<PreviewDetail, ApiError> {
    let target_id = target_id.trim();
    // Scope before existence: a denied grant learns nothing about the row.
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        |access, canonical| {
            if can_read_preview(access, canonical, target_id) {
                Ok(())
            } else {
                Err(ApiError::forbidden(
                    "grant cannot read previews of this project",
                ))
            }
        },
    )
    .await?;
    let summary = target_summary(&state.pool, &app.id, target_id).await?;
    if summary.kind != "preview" {
        return Err(ApiError::bad(
            "target is not a preview (production has no preview URL)",
        ));
    }
    let (url, urls) = preview_urls(
        &app.slug,
        &app.id,
        &summary.source_ref,
        &state.config.tenant_bases(),
    );
    Ok(PreviewDetail {
        target: summary,
        url,
        urls,
    })
}

/// MCP/HTTP shared read: the project's preview targets only (production is
/// excluded). Needs `project:read` on the project.
pub async fn list_previews(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<Vec<TargetSummary>, ApiError> {
    let targets = super::farol_ops::list_targets(state, access, project).await?;
    Ok(targets
        .into_iter()
        .filter(|t| t.kind == "preview")
        .collect())
}

/// MCP/HTTP shared mutation: tear a preview target down — its environment
/// fleet and `envs/` storage first, then its target row, attempts, and
/// target-scoped grants. Needs `project:preview` on the project, or a
/// target-scoped preview grant naming the target. Production targets are
/// refused. The teardown runs detached from the request handler (a dropped
/// client cannot stop it partway), like the v1 environment delete.
pub async fn delete_preview(
    state: &AppState,
    access: &Access,
    project: &str,
    target_id: &str,
) -> Result<PreviewDeleted, ApiError> {
    let target_id = target_id.trim();
    // Scope before existence: a denied grant learns nothing about the
    // project or its targets (no 403/404 oracle either way).
    let app = super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        |access, canonical| {
            if can_delete_preview(access, canonical, target_id) {
                Ok(())
            } else {
                Err(ApiError::forbidden(
                    "grant cannot delete previews of this project",
                ))
            }
        },
    )
    .await?;
    let summary = target_summary(&state.pool, &app.id, target_id).await?;
    if summary.kind != "preview" {
        return Err(ApiError::bad("refusing to delete the production target"));
    }
    // Fleet + storage first (same guarded teardown the ref-deleted path
    // uses), target row last. An environment that was never deployed simply
    // has no row to tear down.
    let work_state = state.clone();
    let work_app = app.id.clone();
    let work_ref = summary.source_ref.clone();
    let work_target = target_id.to_string();
    let outcome = crate::service::detached::run(format!("preview:{work_target}"), async move {
        if let Some(env) = crate::db::get_environment_by_ref(&work_state.pool, &work_app, &work_ref)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
        {
            crate::host::env_teardown::teardown_env_by_id(&work_state, &work_app, &env.id)
                .await
                .map_err(|e| ApiError::internal(format!("preview teardown failed: {e:#}")))?;
        }
        if let Err(e) =
            crate::host::edge_table::push_routes(&work_state.pool, &work_state.config).await
        {
            tracing::warn!(error = %format!("{e:#}"), "caddy rewrite after preview delete");
        }
        if !crate::deployment_target::delete_target(&work_state.pool, &work_target)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
        {
            return Err(ApiError::not_found("preview target not found"));
        }
        Ok(())
    })
    .await;
    let outcome_word = match &outcome {
        Ok(()) => "ok",
        Err(ApiError::NotFound(_)) => "missing",
        Err(_) => "failed",
    };
    audit_mutation(
        &state.pool,
        access,
        "preview.delete",
        &app.id,
        Some(target_id),
        None,
        outcome_word,
    )
    .await;
    outcome?;
    Ok(PreviewDeleted {
        target_id: target_id.to_string(),
        deleted: true,
    })
}

/// v2 route table for this module.
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route(
            "/projects/{project_id}/previews",
            post(create_preview_handler),
        )
        .farol_route(
            "/projects/{project_id}/previews/{target_id}",
            get(get_preview_handler).delete(delete_preview_handler),
        )
}

/// OpenAPI surface of this module.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(create_preview_handler, get_preview_handler, delete_preview_handler),
    components(schemas(
        CreatePreviewBody,
        Preview,
        PreviewDetail,
        PreviewDeleted,
        TargetAttempt,
        TargetSummary
    ))
)]
pub struct PreviewApi;

#[utoipa::path(
    post,
    path = "/api/v1/projects/{project_id}/previews",
    params(("project_id" = String, Path, description = "Project id")),
    request_body = CreatePreviewBody,
    responses(
        (status = 201, description = "Preview target with the queued deploy and flat URLs", body = Preview),
        (status = 400, description = "Not a usable branch ref"),
        (status = 404, description = "Unknown project or unpushed ref")
    ),
    security(("grant" = []))
)]
async fn create_preview_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Json(body): Json<CreatePreviewBody>,
) -> Result<impl IntoResponse, ApiError> {
    let preview = create_preview(&state, &access, &project_id, &body.source_ref).await?;
    Ok((StatusCode::CREATED, Json(preview)))
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/previews/{target_id}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("target_id" = String, Path, description = "Preview target row id")
    ),
    responses(
        (status = 200, description = "Preview target with flat URLs", body = PreviewDetail),
        (status = 404, description = "Unknown project or target")
    ),
    security(("grant" = []))
)]
async fn get_preview_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, target_id)): Path<(String, String)>,
) -> Result<Json<PreviewDetail>, ApiError> {
    get_preview(&state, &access, &project_id, &target_id)
        .await
        .map(Json)
}

#[utoipa::path(
    delete,
    path = "/api/v1/projects/{project_id}/previews/{target_id}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("target_id" = String, Path, description = "Preview target row id")
    ),
    responses(
        (status = 204, description = "Preview torn down"),
        (status = 404, description = "Unknown project or target")
    ),
    security(("grant" = []))
)]
async fn delete_preview_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, target_id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    delete_preview(&state, &access, &project_id, &target_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::Resource;

    fn project_access(project_id: &str) -> Access {
        Access {
            grant_id: "test-grant".to_string(),
            principal_id: "test-agent".to_string(),
            scopes: vec![Scope::ProjectPreview],
            resource: Resource::Project {
                project_id: project_id.to_string(),
            },
            expires_at: None,
        }
    }

    fn reader_access(project_id: &str) -> Access {
        Access {
            grant_id: "test-grant".to_string(),
            principal_id: "test-agent".to_string(),
            scopes: vec![Scope::ProjectRead],
            resource: Resource::Project {
                project_id: project_id.to_string(),
            },
            expires_at: None,
        }
    }
    async fn git(dir: &std::path::Path, args: &[&str]) -> String {
        crate::host::exec::run_cmd(
            "git",
            args,
            Some(dir),
            &[
                ("GIT_AUTHOR_NAME", "Test"),
                ("GIT_AUTHOR_EMAIL", "test@example.com"),
                ("GIT_COMMITTER_NAME", "Test"),
                ("GIT_COMMITTER_EMAIL", "test@example.com"),
            ],
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap_or_else(|e| panic!("git {args:?}: {e:#}"))
    }

    /// A bare push mirror carrying `branch` at a fresh commit, the way a
    /// native-git push leaves it. Returns the tip SHA.
    async fn seed_branch(harness: &Harness, slug: &str, branch: &str) -> String {
        let bare = crate::host::git_http::http_bare(&harness.state.config, slug);
        let work = harness.dir.join(format!("work-{branch}"));
        std::fs::create_dir_all(&work).expect("worktree");
        std::fs::write(work.join("index.ts"), "export const a = 1;\n").expect("source");
        git(&work, &["init", "-q", "--initial-branch=main", "."]).await;
        git(&work, &["add", "-A"]).await;
        git(&work, &["commit", "-qm", "init"]).await;
        git(&work, &["branch", "-q", branch]).await;
        std::fs::create_dir_all(bare.parent().expect("mirror parent")).expect("mirror parent");
        git(
            &harness.dir,
            &[
                "init",
                "-q",
                "--bare",
                "--initial-branch=main",
                bare.to_str().expect("mirror path"),
            ],
        )
        .await;
        git(
            &work,
            &[
                "push",
                "-q",
                bare.to_str().expect("mirror path"),
                &format!("{branch}:refs/heads/{branch}"),
            ],
        )
        .await;
        git(&bare, &["rev-parse", &format!("refs/heads/{branch}")])
            .await
            .trim()
            .to_string()
    }

    #[tokio::test]
    async fn create_needs_preview_scope() {
        let harness = Harness::new().await;
        let app = harness.seed_app("prev-scope").await;
        // A project:read grant cannot create previews.
        let denied = create_preview(&harness.state, &reader_access(&app.id), &app.id, "feat").await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))), "{denied:?}");
        // Neither can a preview grant for another project (no oracle: 403,
        // not 404).
        let other = harness.seed_app("prev-other").await;
        let denied =
            create_preview(&harness.state, &project_access(&other.id), &app.id, "feat").await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))), "{denied:?}");
        harness.finish().await;
    }

    #[tokio::test]
    async fn create_is_idempotent_and_queues_the_tip() {
        let harness = Harness::new().await;
        let app = harness.seed_app("prev-idem").await;
        let tip = seed_branch(&harness, &app.slug, "feat").await;
        let access = project_access(&app.id);
        // A bare branch name resolves to its refs/heads/ ref.
        let first = create_preview(&harness.state, &access, &app.id, "feat")
            .await
            .expect("create");
        assert_eq!(first.target.source_ref, "refs/heads/feat");
        assert_eq!(first.target.desired_sha.as_deref(), Some(tip.as_str()));
        assert_eq!(first.deployment.sha, tip);
        assert!(first.url.starts_with("https://"));
        assert!(first.url.contains("-p-"), "flat hostname: {}", first.url);
        // The driver's preview gate: the environment row the attempt
        // driver maps the target through must exist with the same ref.
        let env =
            crate::db::get_environment_by_ref(&harness.state.pool, &app.id, "refs/heads/feat")
                .await
                .expect("env lookup")
                .expect("preview environment provisioned");
        assert_eq!(env.git_ref, "refs/heads/feat");
        // Repeating the ref returns the same target and environment and
        // coalesces onto the in-flight attempt instead of queueing a
        // second deploy.
        let second = create_preview(&harness.state, &access, &app.id, "refs/heads/feat")
            .await
            .expect("recreate");
        assert_eq!(second.target.id, first.target.id);
        assert_eq!(second.deployment.id, first.deployment.id);
        let env_again =
            crate::db::get_environment_by_ref(&harness.state.pool, &app.id, "refs/heads/feat")
                .await
                .expect("env lookup")
                .expect("preview environment kept");
        assert_eq!(env_again.id, env.id, "no duplicate environment row");
        // The detail read carries the same flat URL.
        let detail = get_preview(&harness.state, &access, &app.id, &first.target.id)
            .await
            .expect("detail");
        assert_eq!(detail.url, first.url);
        harness.finish().await;
    }

    /// Two concurrent creates for the same ref mint one environment row: both
    /// miss the first lookup, but the port claim serializes them, so the
    /// second re-check finds the first's row instead of leaking a duplicate
    /// (only the newest row is ever torn down).
    #[tokio::test]
    async fn concurrent_create_makes_one_environment() {
        let harness = Harness::new().await;
        let app = harness.seed_app("prev-race").await;
        seed_branch(&harness, &app.slug, "feat").await;
        let access = project_access(&app.id);
        let (first, second) = tokio::join!(
            ensure_preview_environment(
                &harness.state,
                &access,
                &app.id,
                &app.slug,
                "feat",
                "refs/heads/feat",
            ),
            ensure_preview_environment(
                &harness.state,
                &access,
                &app.id,
                &app.slug,
                "feat",
                "refs/heads/feat",
            ),
        );
        let first = first.expect("first create");
        let second = second.expect("second create");
        assert_eq!(first.id, second.id, "one environment row");
        let count = crate::db::count_environments_for_app(&harness.state.pool, &app.id)
            .await
            .expect("count");
        assert_eq!(count, 1, "concurrent creates share one row");
        harness.finish().await;
    }

    /// Re-creating an existing preview at the cap still reports its tip: the
    /// idempotent lookup runs before the caps check, so only genuinely new
    /// rows can 409.
    #[tokio::test]
    async fn recreate_at_the_cap_still_reports_the_tip() {
        let harness = Harness::with_config(|cfg| cfg.max_environments_per_app = 1).await;
        let app = harness.seed_app("prev-cap").await;
        seed_branch(&harness, &app.slug, "feat").await;
        seed_branch(&harness, &app.slug, "other").await;
        let access = project_access(&app.id);
        create_preview(&harness.state, &access, &app.id, "feat")
            .await
            .expect("create");
        let again = create_preview(&harness.state, &access, &app.id, "refs/heads/feat")
            .await
            .expect("recreate at the cap");
        assert_eq!(again.target.source_ref, "refs/heads/feat");
        let denied = create_preview(&harness.state, &access, &app.id, "other").await;
        assert!(
            matches!(denied, Err(ApiError::Conflict(_))),
            "a new preview still hits the cap: {denied:?}"
        );
        harness.finish().await;
    }

    /// A flat hostname taken by a tenant slug host refuses the preview: the
    /// edge would serve the tenant there, so the row must never exist (a
    /// grant bounce at the tenant-owned host would leak the token). The
    /// shadowing row below is a pre-reservation legacy (`db::create_app`
    /// takes any slug; the service layer refuses the shape for new apps).
    #[tokio::test]
    async fn create_refuses_a_shadowed_flat_host() {
        let harness = Harness::new().await;
        let app = harness.seed_app("shadow-victim").await;
        let bases = harness.state.config.tenant_bases();
        let base = bases.first().cloned().expect("tenant base");
        let flat = crate::host::preview_auth::flat_preview_hostname(
            &app.slug,
            &app.id,
            "refs/heads/feat",
            &base,
        );
        let label = flat
            .strip_suffix(&format!(".{base}"))
            .expect("flat host hangs under the base");
        harness.seed_app(label).await;
        let denied =
            create_preview(&harness.state, &project_access(&app.id), &app.id, "feat").await;
        assert!(
            matches!(denied, Err(ApiError::Conflict(_))),
            "a tenant-owned flat host refuses the preview: {denied:?}"
        );
        harness.finish().await;
    }

    #[tokio::test]
    async fn create_rejects_production_and_unknown_refs() {
        let harness = Harness::new().await;
        let app = harness.seed_app("prev-refs").await;
        seed_branch(&harness, &app.slug, "feat").await;
        let access = project_access(&app.id);
        for bad in [
            "production",
            "refs/heads/production",
            "main",
            "refs/heads/main",
            "",
            "refs/heads/../x",
        ] {
            let denied = create_preview(&harness.state, &access, &app.id, bad).await;
            assert!(
                matches!(denied, Err(ApiError::BadRequest(_))),
                "{bad}: {denied:?}"
            );
        }
        let missing = create_preview(&harness.state, &access, &app.id, "never-pushed").await;
        assert!(matches!(missing, Err(ApiError::NotFound(_))), "{missing:?}");
        // Unknown refs leave no orphan target or environment rows behind.
        crate::deployment_target::store::apply_schema(&harness.state.pool)
            .await
            .expect("targets schema");
        let targets: Vec<(String,)> =
            sqlx::query_as("SELECT id FROM deployment_target WHERE app_id = ?")
                .bind(&app.id)
                .fetch_all(&harness.state.pool)
                .await
                .expect("target lookup");
        assert!(targets.is_empty(), "no orphan targets");
        let env = crate::db::get_environment_by_ref(
            &harness.state.pool,
            &app.id,
            "refs/heads/never-pushed",
        )
        .await
        .expect("env lookup");
        assert!(env.is_none(), "no orphan environment");
        harness.finish().await;
    }

    #[tokio::test]
    async fn delete_needs_preview_scope_and_owns_its_project() {
        let harness = Harness::new().await;
        let app = harness.seed_app("prev-del-scope").await;
        let other = harness.seed_app("prev-del-other").await;
        let tip = seed_branch(&harness, &app.slug, "feat").await;
        let created = create_preview(&harness.state, &project_access(&app.id), &app.id, "feat")
            .await
            .expect("create");
        assert_eq!(created.deployment.sha, tip);
        // Reader grants and other projects' grants are refused before any
        // existence check (403, never 404) — including for projects and
        // targets that do not exist at all.
        let denied = delete_preview(
            &harness.state,
            &reader_access("no-such-project"),
            "no-such-project",
            "no-such-target",
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))), "{denied:?}");
        let denied = delete_preview(
            &harness.state,
            &reader_access(&app.id),
            &app.id,
            &created.target.id,
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))), "{denied:?}");
        let denied = delete_preview(
            &harness.state,
            &project_access(&other.id),
            &app.id,
            &created.target.id,
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))), "{denied:?}");
        // A target-scoped preview grant naming the target may delete it.
        let scoped = Access {
            grant_id: "scoped-grant".to_string(),
            principal_id: "test-agent".to_string(),
            scopes: vec![Scope::ProjectPreview],
            resource: Resource::Target {
                project_id: app.id.clone(),
                target_id: created.target.id.clone(),
            },
            expires_at: None,
        };
        delete_preview(&harness.state, &scoped, &app.id, &created.target.id)
            .await
            .expect("target-scoped delete");
        let gone = get_preview(
            &harness.state,
            &project_access(&app.id),
            &app.id,
            &created.target.id,
        )
        .await;
        assert!(matches!(gone, Err(ApiError::NotFound(_))), "{gone:?}");
        harness.finish().await;
    }

    #[tokio::test]
    async fn delete_refuses_production_and_tears_down_the_target() {
        let harness = Harness::new().await;
        let app = harness.seed_app("prev-del-td").await;
        let access = project_access(&app.id);
        crate::deployment_target::store::apply_schema(&harness.state.pool)
            .await
            .expect("targets schema");
        // Production targets are never deletable through the preview route.
        let production =
            crate::deployment_target::ensure_production_target(&harness.state.pool, &app.id)
                .await
                .expect("production target");
        let denied = delete_preview(&harness.state, &access, &app.id, &production.id).await;
        assert!(matches!(denied, Err(ApiError::BadRequest(_))), "{denied:?}");
        // The create provisioned the environment row itself; the delete
        // tears that row down, then the target row and attempts; a second
        // delete reads 404.
        let tip = seed_branch(&harness, &app.slug, "feat").await;
        let created = create_preview(&harness.state, &access, &app.id, "feat")
            .await
            .expect("create");
        assert_eq!(created.deployment.sha, tip);
        // A target-scoped grant naming the preview is revoked by the delete.
        let now = "2026-12-01T00:00:00.000Z";
        sqlx::query("INSERT INTO principal (id, kind, created_at) VALUES ('agent-1', 'agent', ?)")
            .bind(now)
            .execute(&harness.state.pool)
            .await
            .expect("seed principal");
        sqlx::query(
            "INSERT INTO grant (id, principal_id, label, token_digest, scopes, resource_type, \
             project_id, target_id, expires_at, revoked_at, created_at) \
             VALUES ('grant-1', 'agent-1', 'preview', 'digest-1', '[\"project:preview\"]', \
             'target', ?, ?, NULL, NULL, ?)",
        )
        .bind(&app.id)
        .bind(&created.target.id)
        .bind(now)
        .execute(&harness.state.pool)
        .await
        .expect("seed target grant");
        let deleted = delete_preview(&harness.state, &access, &app.id, &created.target.id)
            .await
            .expect("delete");
        assert_eq!(deleted.target_id, created.target.id);
        let env: Option<(String,)> = sqlx::query_as(
            "SELECT id FROM environment WHERE app_id = ? AND git_ref = 'refs/heads/feat'",
        )
        .bind(&app.id)
        .fetch_optional(&harness.state.pool)
        .await
        .expect("env lookup");
        assert!(env.is_none(), "environment row torn down");
        let target = crate::deployment_target::get_target(&harness.state.pool, &created.target.id)
            .await
            .expect("target lookup");
        assert!(target.is_none(), "target row deleted");
        let revoked: Option<(String,)> =
            sqlx::query_as("SELECT revoked_at FROM grant WHERE id = 'grant-1'")
                .fetch_optional(&harness.state.pool)
                .await
                .expect("grant lookup");
        assert!(
            revoked.is_some_and(|(at,)| !at.is_empty()),
            "target-scoped grant revoked"
        );
        let again = delete_preview(&harness.state, &access, &app.id, &created.target.id).await;
        assert!(matches!(again, Err(ApiError::NotFound(_))), "{again:?}");
        harness.finish().await;
    }

    #[tokio::test]
    async fn list_previews_excludes_production() {
        let harness = Harness::new().await;
        let app = harness.seed_app("prev-list").await;
        seed_branch(&harness, &app.slug, "feat").await;
        create_preview(&harness.state, &project_access(&app.id), &app.id, "feat")
            .await
            .expect("create");
        let previews = list_previews(&harness.state, &reader_access(&app.id), &app.id)
            .await
            .expect("list");
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].source_ref, "refs/heads/feat");
        harness.finish().await;
    }
}
