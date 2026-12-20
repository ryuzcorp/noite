//! Data-plane scope resolution: the project row plus the pinned target and
//! preview environment, gated on the caller's grant.
//!
//! Every data operation resolves this first — scope (403) before existence
//! (404) — then addresses that target's own storage (stack spec §4.2).
//! Denials write their `denied` audit row (best-effort, never masking the
//! denial). Moved out of the REST layer so HTTP, MCP, and the Void compat
//! plane share one gate.

use super::{scrub_error, segment};
use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::db;
use crate::deployment_target;
use crate::models::{App, Environment};
use crate::AppState;

/// The addressed data scope: the project row plus the pinned target (None =
/// the production default), plus the preview environment row when a preview
/// target is addressed (None = production). Every handler resolves this
/// first — scope (403) before existence (404) — then addresses that
/// target's own storage (stack spec §4.2: preview grants never touch
/// production bytes, and production grants addressing a preview never
/// touch production bytes either).
pub struct ResolvedScope {
    pub app: App,
    pub target_id: Option<String>,
    pub env: Option<Environment>,
}

/// Resolve the project row and pin the addressed target, gating on `scope`
/// first: 403 before any existence lookup, so a grant that cannot touch the
/// address learns nothing about which rows exist. A target id that is
/// missing or owned by another project reads as 404. A preview target
/// pins its environment row too, so the call addresses the preview's own
/// storage (stack spec §4.2); a preview target with no deployed environment
/// yet reads as 404. Every denial writes its `denied` audit row
/// (best-effort, never masking the denial): denials name the attempted
/// `action`, never secrets or app data.
pub async fn resolve_scope(
    state: &AppState,
    access: &Access,
    project: &str,
    target: Option<&str>,
    scope: Scope,
    action: &'static str,
) -> Result<ResolvedScope, ApiError> {
    let project = segment(project, "project")?;
    let target = match target {
        None => None,
        Some(t) if t.trim().is_empty() => None,
        Some(t) => Some(segment(t, "target")?),
    };
    // Resolve an id or a slug before the scope check (the canonical row id
    // is what a project grant names); an unknown address is checked against
    // the raw input so an unauthorized caller still reads 403, never a 404
    // project oracle.
    let app = match crate::service::projects::resolve_project(&state.pool, project).await {
        Ok(app) => Some(app),
        Err(ApiError::NotFound(_)) => None,
        Err(error) => return Err(scrub_error(error)),
    };
    let canonical = app.as_ref().map(|app| app.id.as_str()).unwrap_or(project);
    if !access.allows(scope, Some(canonical), target) {
        audit_denied(state, access, action, canonical, target).await;
        return Err(ApiError::forbidden("grant does not allow this data scope"));
    }
    let Some(app) = app else {
        return Err(ApiError::not_found("project not found"));
    };
    // The target check runs after the scope gate and the project lookup,
    // so denials stay ordered 403 before 404.
    let Some(id) = target else {
        return Ok(ResolvedScope {
            app,
            target_id: None,
            env: None,
        });
    };
    let row = match deployment_target::get_target(&state.pool, id).await {
        Ok(Some(row)) if row.app_id == app.id => row,
        Ok(_) => return Err(ApiError::not_found("target not found")),
        Err(e) => return Err(datastore(e)),
    };
    if row.kind != deployment_target::TargetKind::Preview {
        return Ok(ResolvedScope {
            app,
            target_id: Some(row.id),
            env: None,
        });
    }
    let env = match db::get_environment_by_ref(&state.pool, &app.id, &row.source_ref).await {
        Ok(Some(env)) => env,
        Ok(None) => return Err(ApiError::not_found("preview storage not deployed")),
        Err(e) => return Err(datastore(e)),
    };
    Ok(ResolvedScope {
        app,
        target_id: Some(row.id),
        env: Some(env),
    })
}

/// Datastore failure mapped for the client: the chain stays in the runner
/// log, the body stays a generic 500.
fn datastore(e: sqlx::Error) -> ApiError {
    tracing::warn!(error = %e, "project data: datastore read failed");
    ApiError::internal("data store unavailable")
}

/// Best-effort data audit: a failure to append never fails the operation
/// itself, it only logs. Carries who, what, where, and a fixed-word outcome
/// — never secret values or app data. Outcomes are `attempted` (before the
/// backend runs), `ok` / `failed` (after), and `denied` (the gate refused).
pub(crate) async fn audit_data(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &'static str,
    project_id: &str,
    target_id: Option<&str>,
    outcome: &'static str,
) {
    let entry = authority::audit::AuditEntry {
        actor_id: access.principal_id.clone(),
        grant_id: access.grant_id.clone(),
        action: action.to_string(),
        project_id: Some(project_id.to_string()),
        target_id: target_id.map(str::to_string),
        sha: None,
        scopes: access.scopes.clone(),
        outcome: outcome.to_string(),
    };
    if let Err(e) = authority::audit::write_audit(pool, &entry).await {
        tracing::warn!(%e, action, "project data audit write failed");
    }
}

/// Whether an id may appear in an audit row: ids are segment-checked
/// (nonempty, unpadded) but still attacker-controlled (`"!!!"`, a spread of
/// whitespace-trimmed padding), so only identifier-shaped values audit, and
/// only against the grant's own project. Covers real [`Access`] ids (UUIDs)
/// with room to spare.
pub fn auditable_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The gate's `denied` row, written only when it names the grant's own
/// project with a well-formed id: a project-scoped grant denied on its own
/// project audits; an instance grant audits any well-formed id; anything
/// cross-project or malformed is refused silently, so denials cannot mint
/// audit rows against arbitrary projects.
async fn audit_denied(
    state: &AppState,
    access: &Access,
    action: &'static str,
    project: &str,
    target: Option<&str>,
) {
    if !auditable_id(project) {
        return;
    }
    if target.is_some_and(|t| !auditable_id(t)) {
        return;
    }
    let own = match &access.resource {
        authority::Resource::Instance => true,
        authority::Resource::Project { project_id } => project_id == project,
        authority::Resource::Target { project_id, .. } => project_id == project,
    };
    if !own {
        return;
    }
    audit_data(&state.pool, access, action, project, target, "denied").await;
}
