//! Farol data plane: Durable Objects (read-only inspection).
//!
//! Class inventory plus bounded per-class probing against the addressed
//! target's storage. There is no mutation surface. Probes run through the
//! service backend, shared by binding kind.

use crate::api_error::ApiError;
use crate::authority::{Access, Scope};
use crate::service::data as svc;
use crate::AppState;
use axum::{
    extract::{Extension, Path, Query, State},
    Json,
};

use super::{DataError, DoClasses, DoInspect, TargetQuery};

/// Durable Object class names bound in the deployed config. Needs
/// `project:data:read` on the addressed target.
pub async fn do_classes(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
) -> Result<DoClasses, ApiError> {
    let resolved = svc::scope::resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.do.read",
    )
    .await?;
    let mut classes = svc::list(state, &resolved.app.id, resolved.env.as_ref())
        .await
        .map_err(svc::scrub_error)?
        .into_iter()
        .filter(|item| item.kind == "do")
        .map(|item| item.name)
        .collect::<Vec<_>>();
    classes.sort();
    Ok(DoClasses { classes })
}

/// Durable Object inspection for one class: instance ids (capped before
/// probing) plus each handler's own `?read=1` preview. The preview is a
/// convention, not a guarantee — see the host docs. Needs `project:data:read`.
/// There is no mutation surface.
pub async fn do_inspect(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    class: &str,
) -> Result<DoInspect, ApiError> {
    let resolved = svc::scope::resolve_scope(
        state,
        access,
        project,
        target,
        Scope::ProjectDataRead,
        "data.do.read",
    )
    .await?;
    let class = svc::segment(class, "class")?;
    if class.starts_with('-') {
        return Err(ApiError::bad("invalid class"));
    }
    let (preview, truncated) =
        svc::durable::inspect(state, &resolved.app.id, resolved.env.as_ref(), class)
            .await
            .map_err(svc::scrub_error)?;
    Ok(DoInspect {
        class_name: class.to_string(),
        instances: preview.instances,
        truncated,
    })
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/do",
    params(("project_id" = String, Path, description = "Project id"), TargetQuery),
    responses((status = 200, description = "Durable Object classes bound in the deployed config", body = DoClasses), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
pub(crate) async fn list_classes_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    Query(query): Query<TargetQuery>,
) -> Result<Json<DoClasses>, ApiError> {
    do_classes(&state, &access, &project_id, query.target.as_deref())
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/data/do/{class}",
    params(
        ("project_id" = String, Path, description = "Project id"),
        ("class" = String, Path, description = "Durable Object class name"),
        TargetQuery
    ),
    responses((status = 200, description = "Read-only Durable Object inspection", body = DoInspect), (status = 403, description = "Denied: missing data scope, target-scoped grant, or preview target", body = DataError)),
    security(("grant" = []))
)]
pub(crate) async fn inspect_class_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((project_id, class)): Path<(String, String)>,
    Query(query): Query<TargetQuery>,
) -> Result<Json<DoInspect>, ApiError> {
    do_inspect(
        &state,
        &access,
        &project_id,
        query.target.as_deref(),
        &class,
    )
    .await
    .map(Json)
}
