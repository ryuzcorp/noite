//! Project edge state (stack spec §4.5): the service principal sets
//! `active | sleeping | held | suspended | expired` per project. A change
//! rebuilds the edge table immediately (enforcement lags one push, not one
//! tick) and purges the Cloudflare cache for the project's hosts when a
//! token is configured.
//!
//! Auth note: the `/api/v1` route requires `instance:state` (the NoiteIdentity
//! slice owns that scope); this service enforces the same admin gate as
//! `service::limits` and never trusts the caller.

use serde::Serialize;

use crate::api_error::ApiError;
use crate::db;
use crate::AppState;

use super::environments::role_ok;
use super::projects::app_or_404;

fn require(role: Option<&str>, need: &str) -> Result<(), ApiError> {
    match role {
        Some(role) if role_ok(role, need) => Ok(()),
        Some(role) => Err(ApiError::forbidden(format!(
            "role {role:?} may not {need} this project's state"
        ))),
        None => Err(ApiError::forbidden(format!(
            "the {need} role is required for this operation"
        ))),
    }
}

/// A project's edge state as the API serves it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectState {
    pub project_id: String,
    pub state: String,
    pub updated_at: String,
    pub updated_by: String,
}

pub async fn get(state: &AppState, id: &str) -> Result<ProjectState, ApiError> {
    let app = app_or_404(state, id.trim()).await?;
    let row_state = db::get_project_state(&state.pool, &app.id)
        .await
        .map_err(|_| ApiError::internal("state read failed"))?;
    Ok(ProjectState {
        project_id: app.id,
        state: row_state,
        updated_at: app.updated_at,
        updated_by: String::new(),
    })
}

/// Validate one edge state value exactly as `PUT .../state` accepts it.
/// Shared with the service-plane create, which refuses an invalid initial
/// state before it creates any row.
pub fn validate_state(next: &str) -> Result<(), ApiError> {
    if db::PROJECT_STATES.contains(&next) {
        return Ok(());
    }
    Err(ApiError::bad(format!(
        "unknown state {next:?}: expected one of {}",
        db::PROJECT_STATES.join(", ")
    )))
}

pub async fn set(
    state: &AppState,
    id: &str,
    next: &str,
    role: Option<&str>,
    updated_by: &str,
) -> Result<ProjectState, ApiError> {
    require(role, "admin")?;
    validate_state(next)?;
    let app = app_or_404(state, id.trim()).await?;
    // A live fence or transfer embargo owns the lifecycle. An ordinary state
    // write must not bypass either one (release uses its own guarded path).
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
    // A live migration fence owns the lifecycle: its hold is the agreed
    // state and resume restores it, so a public flip while fenced is a 409
    // (the same statement decides it, so a racing quiesce cannot be
    // overwritten after its transaction commits).
    let applied = db::set_project_state_guarded(&state.pool, &app.id, next, updated_by)
        .await
        .map_err(|_| ApiError::internal("state write failed"))?;
    if !applied {
        return Err(ApiError::conflict_code(
            crate::service::fence::CODE_QUIESCED,
            "project is quiesced for migration; resume it before changing its state",
        ));
    }
    // The edge enforces from the pushed table: rebuild it now so the state
    // lands within one push, and never report success on a refused push.
    crate::host::edge_table::push_routes(&state.pool, &state.config)
        .await
        .map_err(|_| ApiError::internal("edge push failed"))?;
    // The served variant flipped (app <-> state page): purge the project's
    // hosts so edge caches stop serving the stale one. Best-effort — a
    // failed purge warns, the write already landed.
    crate::host::cf_purge::purge_project_hosts(&state.config, &state_hosts(state, &app).await)
        .await;
    let updated_at = crate::models::now_iso();
    Ok(ProjectState {
        project_id: app.id,
        state: next.to_string(),
        updated_at,
        updated_by: updated_by.to_string(),
    })
}

/// Every host that can serve one project: its tenant host under each DNS
/// base plus its verified custom claims. A purge names exactly these, so
/// one project's state flip never clears another project's cache.
pub(crate) async fn state_hosts(state: &AppState, app: &crate::models::App) -> Vec<String> {
    let mut hosts: Vec<String> = state
        .config
        .tenant_bases()
        .iter()
        .map(|base| format!("{}.{}", app.slug, base).to_lowercase())
        .collect();
    if let Ok(domains) = db::list_app_domains(&state.pool).await {
        hosts.extend(
            domains
                .iter()
                .filter(|d| d.app_id == app.id && d.is_verified())
                .map(|d| d.hostname.to_lowercase()),
        );
    }
    hosts.sort();
    hosts.dedup();
    hosts
}
