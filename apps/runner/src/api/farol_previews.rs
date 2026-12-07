//! Native-git preview lifecycle (SPEC-V2 §10): `POST
//! /v2/projects/{project_id}/previews` creates (idempotently) the unified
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

/// POST body: the branch to preview, as `refs/heads/<branch>` or a bare
/// branch name (`main` for `refs/heads/main`).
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
struct AppRef {
    id: String,
    slug: String,
}

async fn project_ref(pool: &sqlx::SqlitePool, project: &str) -> Result<AppRef, ApiError> {
    let row: Option<AppRef> = sqlx::query_as("SELECT id, slug FROM app WHERE id = ? LIMIT 1")
        .bind(project.trim())
        .fetch_optional(pool)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    row.ok_or_else(|| ApiError::not_found("project not found"))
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

/// Normalize the create body to a canonical preview `source_ref`: a bare
/// branch name gains the `refs/heads/` prefix; `production` (bare or full)
/// is refused — production deploys keep their own endpoint.
fn canonical_source_ref(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    let branch = trimmed.strip_prefix("refs/heads/").unwrap_or(trimmed);
    match crate::host::reconcile::branch_source_ref(branch) {
        Some(source_ref) => Ok(source_ref),
        None => Err(ApiError::bad(
            "sourceRef must be a branch name (refs/heads/<branch>); production is not a preview",
        )),
    }
}

/// MCP/HTTP shared mutation: get-or-create the unified preview target for
/// `(project, source_ref)` and queue a deploy of the ref's current tip.
/// Needs `project:preview` on the project. Repeating the same ref returns
/// the same target; a repeated SHA coalesces onto the in-flight attempt.
pub async fn create_preview(
    state: &AppState,
    access: &Access,
    project: &str,
    source_ref: &str,
) -> Result<Preview, ApiError> {
    use crate::deployment_target::{
        advance_desired, ensure_preview_target, get_deployment, open_deployment,
    };
    let project = project.trim();
    require_project_preview(access, project)?;
    let app = project_ref(&state.pool, project).await?;
    let source_ref = canonical_source_ref(source_ref)?;
    crate::deployment_target::store::apply_schema(&state.pool)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let target = ensure_preview_target(&state.pool, &app.id, &source_ref)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    // Native-git tip: the local push mirror's live ref. A ref nobody pushed
    // is a 404, never an invented SHA; a git failure is a 500.
    let bare = crate::host::git_http::http_bare(&state.config, &app.slug);
    let tips = crate::host::mirror::live_refs(&bare)
        .await
        .map_err(|e| ApiError::internal(format!("preview ref listing failed: {e}")))?;
    let Some(sha) = tips.get(&source_ref).cloned() else {
        return Err(ApiError::not_found(
            "unknown ref (push the branch to the project's git remote first)",
        ));
    };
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
    let summary = target_summary(&state.pool, &app.id, &target.id).await?;
    let (url, urls) = preview_urls(
        &app.slug,
        &app.id,
        &source_ref,
        &state.config.tenant_bases(),
    );
    Ok(Preview {
        target: summary,
        deployment: TargetAttempt {
            id: row.id,
            project_id: app.id,
            target_id: row.target_id,
            source_ref: source_ref.clone(),
            generation: row.generation,
            sha: row.sha,
            intent: row.intent.as_str().to_string(),
            status: row.status.as_str().to_string(),
            error: row.error,
            created_at: row.created_at,
            updated_at: row.updated_at,
        },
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
    let project = project.trim();
    let target_id = target_id.trim();
    // Scope before existence: a denied grant learns nothing about the row.
    if !can_read_preview(access, project, target_id) {
        return Err(ApiError::forbidden(
            "grant cannot read previews of this project",
        ));
    }
    let app = project_ref(&state.pool, project).await?;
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
/// fleet and `envs/` storage first, then its target row and attempts.
/// Needs `project:preview` on the project, or a target-scoped preview grant
/// naming the target. Production targets are refused.
pub async fn delete_preview(
    state: &AppState,
    access: &Access,
    project: &str,
    target_id: &str,
) -> Result<PreviewDeleted, ApiError> {
    let project = project.trim();
    let target_id = target_id.trim();
    let app = project_ref(&state.pool, project).await?;
    if !can_delete_preview(access, &app.id, target_id) {
        // Scope checked before existence: no oracle either way.
        return Err(ApiError::forbidden(
            "grant cannot delete previews of this project",
        ));
    }
    let summary = target_summary(&state.pool, &app.id, target_id).await?;
    if summary.kind != "preview" {
        return Err(ApiError::bad("refusing to delete the production target"));
    }
    // Fleet + storage first (same guarded teardown the ref-deleted path
    // uses), target row last. An environment that was never deployed simply
    // has no row to tear down.
    if let Some(env) = crate::db::get_environment_by_ref(&state.pool, &app.id, &summary.source_ref)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        crate::host::env_teardown::teardown_env_by_id(state, &app.id, &env.id)
            .await
            .map_err(|e| ApiError::internal(format!("preview teardown failed: {e:#}")))?;
    }
    let removed = crate::deployment_target::delete_target(&state.pool, target_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    audit_mutation(
        &state.pool,
        access,
        "preview.delete",
        &app.id,
        Some(target_id),
        None,
        if removed { "ok" } else { "missing" },
    )
    .await;
    if !removed {
        return Err(ApiError::not_found("preview target not found"));
    }
    Ok(PreviewDeleted {
        target_id: target_id.to_string(),
        deleted: true,
    })
}

/// v2 route table for this module.
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/v2/projects/{project_id}/previews",
            post(create_preview_handler),
        )
        .route(
            "/v2/projects/{project_id}/previews/{target_id}",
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
    path = "/v2/projects/{project_id}/previews",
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
    path = "/v2/projects/{project_id}/previews/{target_id}",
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
    path = "/v2/projects/{project_id}/previews/{target_id}",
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
        // Repeating the ref returns the same target and coalesces onto the
        // in-flight attempt instead of queueing a second deploy.
        let second = create_preview(&harness.state, &access, &app.id, "refs/heads/feat")
            .await
            .expect("recreate");
        assert_eq!(second.target.id, first.target.id);
        assert_eq!(second.deployment.id, first.deployment.id);
        // The detail read carries the same flat URL.
        let detail = get_preview(&harness.state, &access, &app.id, &first.target.id)
            .await
            .expect("detail");
        assert_eq!(detail.url, first.url);
        harness.finish().await;
    }

    #[tokio::test]
    async fn create_rejects_production_and_unknown_refs() {
        let harness = Harness::new().await;
        let app = harness.seed_app("prev-refs").await;
        seed_branch(&harness, &app.slug, "feat").await;
        let access = project_access(&app.id);
        for bad in ["production", "refs/heads/production", "", "refs/heads/../x"] {
            let denied = create_preview(&harness.state, &access, &app.id, bad).await;
            assert!(
                matches!(denied, Err(ApiError::BadRequest(_))),
                "{bad}: {denied:?}"
            );
        }
        let missing = create_preview(&harness.state, &access, &app.id, "never-pushed").await;
        assert!(matches!(missing, Err(ApiError::NotFound(_))), "{missing:?}");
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
        // existence check (403, never 404).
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
        // A deployed preview tears down its environment row, then its target
        // row and attempts; a second delete reads 404.
        let tip = seed_branch(&harness, &app.slug, "feat").await;
        let created = create_preview(&harness.state, &access, &app.id, "feat")
            .await
            .expect("create");
        assert_eq!(created.deployment.sha, tip);
        sqlx::query(
            "INSERT INTO environment (id, app_id, label, kind, git_ref, created_by, \
             fleet_bucket, listen_port, internal_port, desired_state, created_at, updated_at) \
             VALUES ('env-feat', ?, 'feat', 'branch', 'refs/heads/feat', '', \
             's3://bucket/envs/prev-del-td/feat', 32100, 32101, 'running', \
             '2026-12-01T00:00:00.000Z', '2026-12-01T00:00:00.000Z')",
        )
        .bind(&app.id)
        .execute(&harness.state.pool)
        .await
        .expect("seed environment");
        let deleted = delete_preview(&harness.state, &access, &app.id, &created.target.id)
            .await
            .expect("delete");
        assert_eq!(deleted.target_id, created.target.id);
        let env: Option<(String,)> =
            sqlx::query_as("SELECT id FROM environment WHERE id = 'env-feat'")
                .fetch_optional(&harness.state.pool)
                .await
                .expect("env lookup");
        assert!(env.is_none(), "environment row torn down");
        let target = crate::deployment_target::get_target(&harness.state.pool, &created.target.id)
            .await
            .expect("target lookup");
        assert!(target.is_none(), "target row deleted");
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
