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

use crate::api_error::ApiError;
use crate::authority::Access;
use crate::AppState;

use crate::service::deployments::{TargetAttempt, TargetSummary};
use crate::service::environments::{CreatePreviewBody, Preview, PreviewDeleted, PreviewDetail};

/// Route table for this module.
pub fn router() -> Router<AppState> {
    use crate::api::v1::V1RouteExt;
    Router::new()
        .v1_route(
            "/projects/{project_id}/previews",
            post(create_preview_handler),
        )
        .v1_route(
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
    let preview = crate::service::environments::create_preview(
        &state,
        &access,
        &project_id,
        &body.source_ref,
    )
    .await?;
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
    crate::service::environments::get_preview(&state, &access, &project_id, &target_id)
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
    crate::service::environments::delete_preview(&state, &access, &project_id, &target_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::Scope;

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

    /// The branch published to the platform node through the server-side
    /// CAS path, the way a native-git push leaves it after the proxy. The
    /// mirror syncs from the node, so a direct mirror write would not
    /// survive the read. Returns the tip SHA.
    async fn seed_branch(
        harness: &Harness,
        app: &crate::models::App,
        branch: &str,
    ) -> String {
        let bare = crate::git::git_http::http_bare(&harness.state.config, &app.slug);
        let work = harness.dir.join(format!("work-{branch}"));
        std::fs::create_dir_all(&work).expect("worktree");
        std::fs::write(work.join("index.ts"), "export const a = 1;\n").expect("source");
        git(&work, &["init", "-q", "--initial-branch=main", "."]).await;
        git(&work, &["add", "-A"]).await;
        git(&work, &["commit", "-qm", "init"]).await;
        git(&work, &["branch", "-q", branch]).await;
        let sha = git(&work, &["rev-parse", branch])
            .await
            .trim()
            .to_string();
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
            &bare,
            &[
                "fetch",
                "-q",
                work.to_str().expect("work path"),
                &format!("{branch}:refs/heads/{branch}"),
            ],
        )
        .await;
        let refname = format!("refs/heads/{branch}");
        crate::git::forge::publish_refname(&harness.state, app, &refname, None, Some(&sha))
            .await
            .expect("publish branch");
        sha
    }

    #[tokio::test]
    async fn create_needs_preview_scope() {
        let harness = Harness::new().await;
        let app = harness.seed_app("prev-scope").await;
        // A project:read grant cannot create previews.
        let denied = crate::service::environments::create_preview(
            &harness.state,
            &reader_access(&app.id),
            &app.id,
            "feat",
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))), "{denied:?}");
        // Neither can a preview grant for another project (no oracle: 403,
        // not 404).
        let other = harness.seed_app("prev-other").await;
        let denied = crate::service::environments::create_preview(
            &harness.state,
            &project_access(&other.id),
            &app.id,
            "feat",
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))), "{denied:?}");
        harness.finish().await;
    }

    #[tokio::test]
    async fn create_is_idempotent_and_queues_the_tip() {
        let harness = Harness::new().await;
        let app = harness.seed_app("prev-idem").await;
        let tip = seed_branch(&harness, &app, "feat").await;
        let access = project_access(&app.id);
        // A bare branch name resolves to its refs/heads/ ref.
        let first =
            crate::service::environments::create_preview(&harness.state, &access, &app.id, "feat")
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
        let second = crate::service::environments::create_preview(
            &harness.state,
            &access,
            &app.id,
            "refs/heads/feat",
        )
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
        let detail = crate::service::environments::get_preview(
            &harness.state,
            &access,
            &app.id,
            &first.target.id,
        )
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
        seed_branch(&harness, &app, "feat").await;
        let access = project_access(&app.id);
        let (first, second) = tokio::join!(
            crate::service::environments::ensure_preview_environment(
                &harness.state,
                &access,
                &app.id,
                &app.slug,
                "feat",
                "refs/heads/feat",
            ),
            crate::service::environments::ensure_preview_environment(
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
        seed_branch(&harness, &app, "feat").await;
        seed_branch(&harness, &app, "other").await;
        let access = project_access(&app.id);
        crate::service::environments::create_preview(&harness.state, &access, &app.id, "feat")
            .await
            .expect("create");
        let again = crate::service::environments::create_preview(
            &harness.state,
            &access,
            &app.id,
            "refs/heads/feat",
        )
        .await
        .expect("recreate at the cap");
        assert_eq!(again.target.source_ref, "refs/heads/feat");
        let denied =
            crate::service::environments::create_preview(&harness.state, &access, &app.id, "other")
                .await;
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
        let flat = crate::edge::preview_auth::flat_preview_hostname(
            &app.slug,
            &app.id,
            "refs/heads/feat",
            &base,
        );
        let label = flat
            .strip_suffix(&format!(".{base}"))
            .expect("flat host hangs under the base");
        harness.seed_app(label).await;
        let denied = crate::service::environments::create_preview(
            &harness.state,
            &project_access(&app.id),
            &app.id,
            "feat",
        )
        .await;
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
        seed_branch(&harness, &app, "feat").await;
        let access = project_access(&app.id);
        for bad in [
            "production",
            "refs/heads/production",
            "main",
            "refs/heads/main",
            "",
            "refs/heads/../x",
        ] {
            let denied =
                crate::service::environments::create_preview(&harness.state, &access, &app.id, bad)
                    .await;
            assert!(
                matches!(denied, Err(ApiError::BadRequest(_))),
                "{bad}: {denied:?}"
            );
        }
        let missing = crate::service::environments::create_preview(
            &harness.state,
            &access,
            &app.id,
            "never-pushed",
        )
        .await;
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
        let tip = seed_branch(&harness, &app, "feat").await;
        let created = crate::service::environments::create_preview(
            &harness.state,
            &project_access(&app.id),
            &app.id,
            "feat",
        )
        .await
        .expect("create");
        assert_eq!(created.deployment.sha, tip);
        // Reader grants and other projects' grants are refused before any
        // existence check (403, never 404) — including for projects and
        // targets that do not exist at all.
        let denied = crate::service::environments::delete_preview(
            &harness.state,
            &reader_access("no-such-project"),
            "no-such-project",
            "no-such-target",
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))), "{denied:?}");
        let denied = crate::service::environments::delete_preview(
            &harness.state,
            &reader_access(&app.id),
            &app.id,
            &created.target.id,
        )
        .await;
        assert!(matches!(denied, Err(ApiError::Forbidden(_))), "{denied:?}");
        let denied = crate::service::environments::delete_preview(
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
        crate::service::environments::delete_preview(
            &harness.state,
            &scoped,
            &app.id,
            &created.target.id,
        )
        .await
        .expect("target-scoped delete");
        let gone = crate::service::environments::get_preview(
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
        let denied = crate::service::environments::delete_preview(
            &harness.state,
            &access,
            &app.id,
            &production.id,
        )
        .await;
        assert!(matches!(denied, Err(ApiError::BadRequest(_))), "{denied:?}");
        // The create provisioned the environment row itself; the delete
        // tears that row down, then the target row and attempts; a second
        // delete reads 404.
        let tip = seed_branch(&harness, &app, "feat").await;
        let created =
            crate::service::environments::create_preview(&harness.state, &access, &app.id, "feat")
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
        let deleted = crate::service::environments::delete_preview(
            &harness.state,
            &access,
            &app.id,
            &created.target.id,
        )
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
        let again = crate::service::environments::delete_preview(
            &harness.state,
            &access,
            &app.id,
            &created.target.id,
        )
        .await;
        assert!(matches!(again, Err(ApiError::NotFound(_))), "{again:?}");
        harness.finish().await;
    }

    #[tokio::test]
    async fn list_previews_excludes_production() {
        let harness = Harness::new().await;
        let app = harness.seed_app("prev-list").await;
        seed_branch(&harness, &app, "feat").await;
        crate::service::environments::create_preview(
            &harness.state,
            &project_access(&app.id),
            &app.id,
            "feat",
        )
        .await
        .expect("create");
        let previews = crate::service::environments::list_previews(
            &harness.state,
            &reader_access(&app.id),
            &app.id,
        )
        .await
        .expect("list");
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].source_ref, "refs/heads/feat");
        harness.finish().await;
    }
}
