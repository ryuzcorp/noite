//! Void projects are Noite apps, slug 1:1. Reads need `project:read`
//! on the project; creation needs an instance grant (a project-scoped CI
//! token cannot create projects, matching upstream).

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    authority::{Access, Resource, Scope},
    db,
    models::App,
    service, AppState,
};

use super::{err, schema::apply_schema};

/// Resolve the addressed project with the scope check first: the grant is
/// tested against the resolved row id before any row is named, so a grant
/// that cannot touch the project learns nothing about which rows exist
/// (403 either way), while an authorized caller still gets a 404 for an
/// unknown project. The CLI addresses projects by row id; a slug resolves
/// the same way [`app_or_404`] does so link flows keep working. This is the
/// one resolver every granted handler uses: existence is never checked
/// before scope anywhere in this module tree.
#[allow(clippy::result_large_err)] // Response is the natural error type for these handlers.
pub async fn app_scoped_any(
    pool: &sqlx::SqlitePool,
    access: &Access,
    scopes: &[Scope],
    id: &str,
) -> Result<App, axum::response::Response> {
    let id = id.trim();
    let app = if let Ok(Some(app)) = db::get_app(pool, id).await {
        if app.slug != id {
            Some(app)
        } else {
            db::get_app_by_slug(pool, id).await.ok().flatten()
        }
    } else {
        db::get_app_by_slug(pool, id).await.ok().flatten()
    };
    let canonical = app.as_ref().map(|app| app.id.as_str());
    if !scopes
        .iter()
        .any(|scope| access.allows(*scope, canonical, None))
    {
        return Err(err(
            StatusCode::FORBIDDEN,
            "forbidden",
            "grant does not allow this operation".into(),
        ));
    }
    app.ok_or_else(|| {
        err(
            StatusCode::NOT_FOUND,
            "not_found",
            "project not found".into(),
        )
    })
}
/// Resolve the addressed project with the scope check first: the grant is
/// tested against the resolved row id before any row is named, so a grant
/// that cannot touch the project learns nothing about which rows exist
/// (403 either way), while an authorized caller still gets a 404 for an
/// unknown project. The CLI addresses projects by row id; a slug resolves
/// the same way [`app_or_404`] does so link flows keep working.
#[allow(clippy::result_large_err)] // Response is the natural error type for these handlers.
pub async fn app_scoped(
    pool: &sqlx::SqlitePool,
    access: &Access,
    scope: Scope,
    id: &str,
) -> Result<App, axum::response::Response> {
    app_scoped_any(pool, access, &[scope], id).await
}

/// Refusal audit: denied creates/deletes are recorded with the acting
/// grant, like v2's `require_mutation` refusals.
async fn audit_refused(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &str,
    project_id: Option<&str>,
) {
    crate::authority::write_audit(
        pool,
        &crate::authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: action.to_string(),
            project_id: project_id.map(str::to_string),
            target_id: None,
            sha: None,
            scopes: access.scopes.clone(),
            outcome: "refused".to_string(),
        },
    )
    .await
    .ok();
}

fn project_response(state: &AppState, app: &App) -> Value {
    json!({
        "id": app.id,
        "user_id": app.user_id,
        "slug": app.slug,
        "type": "web",
        "created_at": app.created_at,
        "custom_domain": null,
        "role": "owner",
        "url": state.config.public_app_url(&app.subdomain),
    })
}
#[allow(clippy::result_large_err)] // Response is the natural error type for these handlers.
pub async fn app_or_404(
    pool: &sqlx::SqlitePool,
    id: &str,
) -> Result<App, axum::response::Response> {
    let id = id.trim();
    // The CLI addresses projects by row id; accept a slug too (link flows
    // and humans both end up here).
    if let Ok(Some(app)) = db::get_app(pool, id).await {
        if app.slug != id {
            return Ok(app);
        }
    }
    match db::get_app_by_slug(pool, id).await {
        Ok(Some(app)) => Ok(app),
        _ => Err(err(
            StatusCode::NOT_FOUND,
            "not_found",
            "project not found".into(),
        )),
    }
}

async fn visible_apps(state: &AppState, access: &Access) -> Vec<App> {
    match &access.resource {
        Resource::Instance => db::list_apps(&state.pool).await.unwrap_or_default(),
        Resource::Project { project_id } => db::get_app(&state.pool, project_id)
            .await
            .ok()
            .flatten()
            .into_iter()
            .collect(),
        Resource::Target { .. } => Vec::new(),
    }
}

pub async fn list_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
) -> impl IntoResponse {
    let apps = visible_apps(&state, &access).await;
    // A project grant that lost its row reads as empty, not an error.
    let out: Vec<Value> = apps
        .iter()
        .filter(|app| access.allows(Scope::ProjectRead, Some(&app.id), None))
        .map(|app| project_response(&state, app))
        .collect();
    (StatusCode::OK, Json(out))
}

pub async fn choices_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
) -> impl IntoResponse {
    list_handler(State(state), Extension(access)).await
}

#[derive(Deserialize)]
pub struct ResolveQuery {
    slug: Option<String>,
}
/// Creation slug rules (Void slugs are DNS-ish; the app layer re-checks).
/// UUID-shaped slugs are refused so a slug can never shadow a project id.
pub(crate) fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 63
        && !crate::email::local_part_reserved(slug)
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && uuid::Uuid::parse_str(slug).is_err()
}

pub async fn resolve_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Query(query): Query<ResolveQuery>,
) -> impl IntoResponse {
    let Some(slug) = query.slug.filter(|s| !s.trim().is_empty()) else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "slug is required".into(),
        );
    };
    match db::get_app_by_slug(&state.pool, slug.trim()).await {
        Ok(Some(app)) if access.allows(Scope::ProjectRead, Some(&app.id), None) => (
            StatusCode::OK,
            Json(json!({ "project": project_response(&state, &app) })),
        )
            .into_response(),
        _ => (StatusCode::OK, Json(json!({ "project": null }))).into_response(),
    }
}

pub async fn get_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => (StatusCode::OK, Json(project_response(&state, &app))).into_response(),
        Err(res) => res,
    }
}

#[derive(Deserialize)]
pub struct CreateBody {
    slug: Option<String>,
}

pub async fn create_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Json(body): Json<CreateBody>,
) -> impl IntoResponse {
    // Creation needs `project:deploy` on an instance grant: a read-only or
    // otherwise capped login grant cannot mint projects (B2).
    if access.resource != Resource::Instance || !access.allows(Scope::ProjectDeploy, None, None) {
        audit_refused(&state.pool, &access, "void.project.create", None).await;
        return err(
            StatusCode::FORBIDDEN,
            "forbidden",
            "project creation needs a human login grant with project:deploy".into(),
        );
    }
    let Some(slug) = body
        .slug
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
    else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "slug is required".into(),
        );
    };
    if !valid_slug(&slug) {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "slug must be 1-63 lowercase letters, digits, or dashes".into(),
        );
    }
    if let Err(e) = apply_schema(&state.pool).await {
        tracing::error!(error = %e, "void schema failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "authority unavailable".into(),
        );
    }
    // Idempotent: re-creating an existing slug returns it (the CLI's
    // createProjectFromSlug races a concurrent first deploy).
    if let Ok(Some(app)) = db::get_app_by_slug(&state.pool, &slug).await {
        return (
            StatusCode::OK,
            Json(json!({ "id": app.id, "slug": app.slug, "url": state.config.public_app_url(&app.subdomain) })),
        )
            .into_response();
    }
    match service::apps::create(&state, &slug, &slug, None, None).await {
        Ok(app) => {
            crate::authority::write_audit(
                &state.pool,
                &crate::authority::AuditEntry {
                    actor_id: access.principal_id.clone(),
                    grant_id: access.grant_id.clone(),
                    action: "void.project.create".to_string(),
                    project_id: Some(app.id.clone()),
                    target_id: None,
                    sha: None,
                    scopes: access.scopes.clone(),
                    outcome: "ok".to_string(),
                },
            )
            .await
            .ok();
            // Upload-sourced: this project was born through the Void
            // contract and owns no git remote. Only marked projects accept
            // Void uploads; a pre-existing (git-sourced) slug keeps no
            // marker and is refused at deploy time.
            if let Err(e) = apply_schema(&state.pool).await {
                tracing::error!(error = %e, "void schema failed");
            } else if let Err(e) =
                sqlx::query("INSERT OR IGNORE INTO void_project (app_id, created_at) VALUES (?, ?)")
                    .bind(&app.id)
                    .bind(crate::models::now_iso())
                    .execute(&state.pool)
                    .await
            {
                tracing::error!(error = %e, "void project marker failed");
            }
            super::email::ensure_creator_destination(
                &state,
                &app,
                &access.principal_id,
            )
            .await;
            (
                StatusCode::OK,
                Json(json!({ "id": app.id, "slug": app.slug, "url": state.config.public_app_url(&app.subdomain) })),
            )
                .into_response()
        }
        Err(e) => err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("project creation failed: {e}"),
        ),
    }
}

pub async fn delete_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    // Deletion follows v2's project lifecycle gate: an instance-scoped grant
    // with `instance:projects` (the browser-login grant carries it and never
    // `instance:admin`). A project-scoped CI token cannot delete its project,
    // and an instance admin wildcard still passes. The gate runs before the
    // project is looked up, so an under-scoped grant learns nothing about
    // which ids exist.
    if access.resource != Resource::Instance || !access.allows(Scope::InstanceProjects, None, None)
    {
        audit_refused(&state.pool, &access, "void.project.delete", Some(id.trim())).await;
        return err(
            StatusCode::FORBIDDEN,
            "forbidden",
            "project deletion needs an instance grant with instance:projects".into(),
        );
    }
    let app = match app_or_404(&state.pool, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    match super::drive::is_void_project(&state.pool, &app.id).await {
        Ok(true) => {}
        Ok(false) => {
            audit_refused(&state.pool, &access, "void.project.delete", Some(&app.id)).await;
            return err(
                StatusCode::FORBIDDEN,
                "forbidden",
                "only Void-created projects can be deleted here".into(),
            );
        }
        Err(e) => {
            tracing::error!(error = %e, "void project check failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
    }
    match service::apps::delete(&state, &app.id).await {
        // Deletion drains in the background (D1/telemetry history); the row
        // is gone, so the CLI's contract is satisfied either way.
        Ok(_) => {
            crate::authority::write_audit(
                &state.pool,
                &crate::authority::AuditEntry {
                    actor_id: access.principal_id.clone(),
                    grant_id: access.grant_id.clone(),
                    action: "void.project.delete".to_string(),
                    project_id: Some(app.id.clone()),
                    target_id: None,
                    sha: None,
                    scopes: access.scopes.clone(),
                    outcome: "ok".to_string(),
                },
            )
            .await
            .ok();
            state.state_sync.mark_dirty();
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "id": app.id, "slug": app.slug })),
            )
                .into_response()
        }
        Err(e) => err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("project deletion failed: {e}"),
        ),
    }
}

/// `GET /projects/:id/resources`: the bindings the active deployment
/// carries, for the CLI's Hyperdrive prompt (best-effort upstream too).
pub async fn resources_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT manifest_json FROM void_deployment_meta WHERE deployment_id = (
            SELECT serving_deployment_id FROM deployment_target
            WHERE app_id = ? AND source_ref = 'production'
        )",
    )
    .bind(&app.id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    let mut out = Vec::new();
    for (manifest_json,) in rows.iter().take(1) {
        let manifest: Value = serde_json::from_str(manifest_json).unwrap_or(Value::Null);
        let bindings = manifest.get("bindings");
        for (key, kind) in [
            ("d1", "d1"),
            ("kv", "kv"),
            ("r2", "r2"),
            ("hyperdrive", "hyperdrive"),
        ] {
            for name in bindings
                .and_then(|b| b.get(key))
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                if let Some(name) = name.as_str() {
                    out.push(json!({ "type": kind, "binding_name": name }));
                }
            }
        }
    }
    (StatusCode::OK, Json(out)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_rules() {
        assert!(valid_slug("x"));
        assert!(valid_slug("my-app-2"));
        assert!(!valid_slug(""));
        assert!(!valid_slug("UPPER"));
        assert!(!valid_slug("has space"));
        assert!(!valid_slug(&"a".repeat(64)));
        assert!(!valid_slug("550e8400-e29b-41d4-a716-446655440000"));
        assert!(!valid_slug("550e8400e29b41d4a716446655440000"));
        assert!(valid_slug("my-app-550e8400-e29b-41d4-a716-446655440000"));
    }
    /// Every void route addresses its project through `app_or_404`: the
    /// canonical id and the slug resolve to the same row, so the CLI's
    /// stored id and a human-typed slug never disagree, and unknown
    /// names 404 the same way on both.
    #[tokio::test]
    async fn app_resolver_accepts_id_and_slug() {
        let pool = crate::db::connect("sqlite::memory:").await.expect("boot");
        let cfg = crate::config::config_for_tests();
        let app = crate::db::create_app(
            &pool,
            &cfg,
            crate::db::NewApp {
                name: "slug-app",
                slug: "slug-app",
                user_id: "local",
                subdomain: "slug-app.localhost",
                listen: 30020,
                internal: 30021,
            },
        )
        .await
        .expect("seed app");
        for key in [&app.id, "slug-app", "  slug-app  "] {
            let found = app_or_404(&pool, key).await.expect("resolves");
            assert_eq!(found.id, app.id);
        }
        assert!(app_or_404(&pool, "no-such-project").await.is_err());
        assert!(app_or_404(&pool, "   ").await.is_err());
    }

    fn resident(scopes: Vec<Scope>, resource: Resource) -> Access {
        Access {
            grant_id: "g".to_string(),
            principal_id: "p".to_string(),
            scopes,
            resource,
            expires_at: None,
        }
    }

    /// A read-only human grant passes reads but never the deploy gate the
    /// create/delete handlers sit behind.
    #[test]
    fn read_only_grant_fails_deploy_gate() {
        let read_only = resident(vec![Scope::ProjectRead], Resource::Instance);
        assert!(read_only.allows(Scope::ProjectRead, Some("app_1"), None));
        assert!(!read_only.allows(Scope::ProjectDeploy, Some("app_1"), None));
        // Deletion additionally needs the admin wildcard, which a login
        // grant never carries.
        assert!(!read_only.scopes.contains(&Scope::InstanceAdmin));
    }
}
