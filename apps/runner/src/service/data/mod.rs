//! Tenant storage (shared root): inventory plus the error mapping and the
//! preview guards every backend module builds on.
//!
//! Per-backend implementations live in the child modules (`d1`, `durable`,
//! `kv`, `r2`). Every host call here talks to cello or S3, which report
//! both "the object / table / source is missing" and "the backend broke" as
//! `anyhow` strings. `error` classifies the missing cases as 404 and
//! everything else as 500 — the transport-agnostic fix for the old blanket
//! `conflict` (409).

pub mod d1;
pub mod durable;
pub mod kv;
pub mod r2;

use super::projects::app_or_404;
use crate::api_error::ApiError;
use crate::host::storage::{self, StorageItem};
use crate::models::Environment;
use crate::AppState;

/// Map a cello/S3 failure onto HTTP semantics. "Missing" is the only client
/// distinction the messages carry: a missing object, a missing D1 table and a
/// not-yet-deployed source all read as not-found; the batch-size refusal is
/// the caller's own empty/oversize selection, so it reads as bad-request
/// (the v2 handler refuses it the same way before calling down); anything
/// else is internal.
pub fn error(e: anyhow::Error) -> ApiError {
    // A refused durable intent is a typed answer, not a backend failure: the
    // fence may have been published after admission, or the project vanished
    // between the caller's lookup and the arm. Both refuse before the child
    // launches.
    if let Some(refusal) = e.downcast_ref::<crate::db::intent::ArmError>() {
        return match refusal {
            crate::db::intent::ArmError::ProjectGone => ApiError::not_found("project not found"),
            crate::db::intent::ArmError::Quiesced => {
                ApiError::conflict_code(crate::service::fence::CODE_QUIESCED, refusal.to_string())
            }
            crate::db::intent::ArmError::Embargoed => {
                ApiError::conflict_code("project_write_embargoed", refusal.to_string())
            }
            crate::db::intent::ArmError::ClaimLost => {
                ApiError::conflict_code("transfer_claim_lost", refusal.to_string())
            }
            crate::db::intent::ArmError::Unavailable(error) => {
                tracing::warn!(%error, "project data intent write failed");
                ApiError::internal("project data intent state is unavailable")
            }
        };
    }
    let msg = format!("{e:#}");
    if msg.contains("not found")
        || msg.contains("no deployed source")
        || msg.contains("unknown table")
    {
        ApiError::not_found(msg)
    } else if msg.contains("select 1 to") {
        ApiError::bad(msg)
    } else {
        ApiError::internal(msg)
    }
}

/// Fail-fast liveness probe for a preview's storage: no lock is taken, so
/// callers use it only to refuse early (before a spool) or after they already
/// hold the locks in the mandated order. The decisive check always runs
/// under [`live_env_guard`].
pub(crate) async fn env_live_check(
    procs: &crate::host::supervisor::ProcMap,
    pool: &sqlx::SqlitePool,
    app_id: &str,
    env: Option<&Environment>,
) -> Result<(), ApiError> {
    let Some(env) = env else {
        return Ok(());
    };
    if crate::host::supervisor::env_teardown_began(procs, &env.id).await {
        return Err(ApiError::not_found("preview storage is being torn down"));
    }
    match crate::db::get_environment(pool, &env.id).await {
        Ok(Some(row)) if row.app_id == app_id => Ok(()),
        _ => Err(ApiError::not_found("preview storage is being torn down")),
    }
}

/// Hold a preview's mutation lock across one backend call. Lock order is
/// slug lock first, environment lock second — the same order teardown uses
/// (it holds the slug guard from `guarded_teardown_row` while taking this
/// lock exclusive for the wipe) — so a mutation either completes before the
/// wipe starts or refuses after it ends, never mid-wipe, and the two orders
/// can never deadlock. Callers that hold the slug lock (the `d1_*` service
/// calls below take it at entry) take this guard after it; callers with no
/// slug lock (R2) take only this one. Production calls (no environment) need
/// no guard — no teardown can take production storage. The guard is an owned
/// (`'static`) permit, so `run_mutation` closures can move it into their
/// spawned tasks.
pub(crate) async fn live_env_guard(
    procs: &crate::host::supervisor::ProcMap,
    pool: &sqlx::SqlitePool,
    app_id: &str,
    env: Option<&Environment>,
) -> Result<Option<tokio::sync::OwnedRwLockReadGuard<()>>, ApiError> {
    let Some(env) = env else {
        return Ok(None);
    };
    let guard = crate::host::supervisor::env_mut_lock(procs, &env.id)
        .await
        .read_owned()
        .await;
    env_live_check(procs, pool, app_id, Some(env)).await?;
    Ok(Some(guard))
}

pub async fn list(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
) -> Result<Vec<StorageItem>, ApiError> {
    let app = app_or_404(state, id).await?;
    storage::list_storage(&state.config, &app, env)
        .await
        .map_err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The durable arm's refusals keep their exact HTTP meaning: a fence
    /// published after admission is the same typed `409 project_quiesced`
    /// the in-memory gate returns, and a vanished project is a 404.
    #[test]
    fn arm_refusals_map_to_typed_answers() {
        match error(anyhow::Error::new(crate::db::intent::ArmError::Quiesced)) {
            ApiError::ConflictCode { code, .. } => {
                assert_eq!(code, crate::service::fence::CODE_QUIESCED)
            }
            other => panic!("a fenced arm must be a typed conflict: {other:?}"),
        }
        match error(anyhow::Error::new(crate::db::intent::ArmError::ProjectGone)) {
            ApiError::NotFound(_) => {}
            other => panic!("a vanished project must be not-found: {other:?}"),
        }
    }
}
