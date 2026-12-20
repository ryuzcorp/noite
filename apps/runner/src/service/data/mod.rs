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
pub mod scope;

use super::projects::app_or_404;
use crate::api_error::ApiError;
use crate::authority::Access;
use crate::data::storage::{self, StorageItem};
use crate::models::Environment;
use crate::AppState;
use futures::FutureExt as _;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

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
    procs: &crate::fleet::supervisor::ProcMap,
    pool: &sqlx::SqlitePool,
    app_id: &str,
    env: Option<&Environment>,
) -> Result<(), ApiError> {
    let Some(env) = env else {
        return Ok(());
    };
    if crate::fleet::supervisor::env_teardown_began(procs, &env.id).await {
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
    procs: &crate::fleet::supervisor::ProcMap,
    pool: &sqlx::SqlitePool,
    app_id: &str,
    env: Option<&Environment>,
) -> Result<Option<tokio::sync::OwnedRwLockReadGuard<()>>, ApiError> {
    let Some(env) = env else {
        return Ok(None);
    };
    let guard = crate::fleet::supervisor::env_mut_lock(procs, &env.id)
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

/// An address segment (database, table, class, bucket, key, prefix, project,
/// target) with no surrounding whitespace: padding is rejected, never
/// silently trimmed, so `" a"` cannot act on `"a"`.
pub fn segment<'a>(value: &'a str, what: &'static str) -> Result<&'a str, ApiError> {
    if value.is_empty() || value != value.trim() {
        return Err(ApiError::bad(format!("invalid {what}")));
    }
    Ok(value)
}

/// Scrub backend internals at the module boundary: datastore failures carry
/// argv, buckets, and stderr, which must never reach the client. The chain
/// is logged here; the body stays generic. Non-internal errors (bad input,
/// missing rows, denials) already carry safe messages and pass through.
pub fn scrub_error(error: ApiError) -> ApiError {
    match error {
        ApiError::Internal(message) => {
            tracing::warn!(
                message,
                "project data: backend failure (scrubbed from client)"
            );
            ApiError::internal_fixed("data store unavailable")
        }
        other => other,
    }
}

/// Concurrent R2 transfers (uploads plus streaming downloads) before 503.
/// The download holds its slot inside the body stream, so the lane bound
/// covers the slow send — not just the handler.
pub const TRANSFER_CONCURRENCY: usize = 8;
static TRANSFER_LANE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(TRANSFER_CONCURRENCY);
/// One owner's share of the transfer lane: no single account can fill the
/// global lane with stalled downloads or trickled uploads, however many
/// projects it spreads them over.
pub const TRANSFER_PER_OWNER: usize = 2;
/// Concurrent data mutations (D1 writes, raw queries, R2 deletes) before
/// 503. Uploads take only the transfer lane, never this one.
pub const MUTATION_CONCURRENCY: usize = 16;
static MUTATION_LANE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MUTATION_CONCURRENCY);
/// One owner's share of the mutation lane.
pub const MUTATION_PER_OWNER: usize = 4;

/// Per-owner in-use counts, enforcing the share of each lane. A plain
/// mutex is enough: the critical sections never await.
static TRANSFER_COUNTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, usize>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
static MUTATION_COUNTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, usize>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn lane_counts(
    global: &'static std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, usize>>,
    >,
) -> &'static std::sync::Mutex<std::collections::HashMap<String, usize>> {
    global
}

/// A held lane slot: the global semaphore permit plus this project's share
/// count, released together on drop — so an errored, timed-out, or dropped
/// transfer always frees both.
pub struct LaneGuard {
    owner: String,
    transfer: bool,
    _permit: tokio::sync::SemaphorePermit<'static>,
}

impl Drop for LaneGuard {
    fn drop(&mut self) {
        let counts = lane_counts(if self.transfer {
            &TRANSFER_COUNTS
        } else {
            &MUTATION_COUNTS
        });
        let mut counts = counts.lock().expect("lane counts");
        if let Some(n) = counts.get_mut(&self.owner) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                counts.remove(&self.owner);
            }
        }
    }
}

/// Take a transfer slot for `owner` (the app's `user_id`): the per-owner
/// share first, then the global lane. Sheds with 503 `transfer_busy` when
/// either is full — the share keeps one account's stalled bodies, spread
/// over any number of projects, from blocking the rest.
pub fn take_transfer_slot(owner: &str) -> Result<LaneGuard, ApiError> {
    take_lane_slot(
        owner,
        true,
        TRANSFER_PER_OWNER,
        &TRANSFER_LANE,
        &TRANSFER_COUNTS,
        "transfer_busy",
        "R2 transfer concurrency exhausted; retry shortly",
    )
}

/// Take a mutation slot for `owner`, shedding with 503 `mutation_busy`.
pub fn take_mutation_slot(owner: &str) -> Result<LaneGuard, ApiError> {
    take_lane_slot(
        owner,
        false,
        MUTATION_PER_OWNER,
        &MUTATION_LANE,
        &MUTATION_COUNTS,
        "mutation_busy",
        "data mutation concurrency exhausted; retry shortly",
    )
}

#[allow(clippy::too_many_arguments)]
fn take_lane_slot(
    owner: &str,
    transfer: bool,
    share: usize,
    lane: &'static tokio::sync::Semaphore,
    counts: &'static std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, usize>>,
    >,
    code: &'static str,
    message: &'static str,
) -> Result<LaneGuard, ApiError> {
    {
        let mut counts = lane_counts(counts).lock().expect("lane counts");
        let n = counts.get(owner).copied().unwrap_or(0);
        if n >= share {
            return Err(ApiError::busy(code, message));
        }
        counts.insert(owner.to_string(), n + 1);
    }
    match lane.try_acquire() {
        Ok(permit) => Ok(LaneGuard {
            owner: owner.to_string(),
            transfer,
            _permit: permit,
        }),
        Err(_) => {
            let mut counts = lane_counts(counts).lock().expect("lane counts");
            if let Some(n) = counts.get_mut(owner) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    counts.remove(owner);
                }
            }
            Err(ApiError::busy(code, message))
        }
    }
}

/// Grace before the transfer watchdog fires, on top of the size-derived
/// allowance: long enough for honest slow starts, short of forever.
pub const WATCHDOG_BASE: Duration = Duration::from_secs(60);
/// Minimum sustained download rate the watchdog enforces: a client slower
/// than this on average loses its slot (and its backend child) instead of
/// holding the lane open.
pub const WATCHDOG_MIN_RATE: u64 = 256 * 1024;

/// Absolute watchdog deadline for an object of `size` bytes: the grace
/// plus the size at the minimum rate. Pure so the pacing stays
/// unit-testable.
pub fn watchdog_deadline(size: u64) -> Duration {
    WATCHDOG_BASE + Duration::from_secs(size / WATCHDOG_MIN_RATE.max(1))
}

/// Watch a download independently of body polling: after `deadline`, take
/// the guard out of `shared` (freeing the slot even if the client never
/// reads again) and kill the backend child's process group so blocked
/// children cannot pile up across reconnects. A finished stream finds
/// `None` and the task ends silently. Dropping the handle detaches the
/// task; the guard inside still fires.
pub fn spawn_transfer_watchdog(
    shared: Arc<std::sync::Mutex<Option<LaneGuard>>>,
    pid: Option<u32>,
    deadline: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(deadline).await;
        let taken = shared.lock().map(|mut slot| slot.take()).unwrap_or(None);
        if taken.is_some() {
            // Slot freed by the drop above; kill the backend so a stalled
            // client cannot park a blocked child behind every reconnect.
            if let Some(pid) = pid {
                crate::host::exec::kill_group(pid);
            }
        }
    })
}

/// Run a mutation plus its audit in a spawned task that always completes:
/// `attempted` is recorded inside the task before the backend runs, `ok` /
/// `failed` after — even if the handler is dropped (edge timeout)
/// mid-flight, the task runs on and the audit row still lands; even a
/// panicking backend lands `failed` via the unwind guard. The lane sheds
/// with 503 `mutation_busy` past [`MUTATION_CONCURRENCY`]. Returns the
/// backend outcome to the handler, scrubbed of internals at the caller's
/// edge.
pub async fn run_mutation<T, F, Fut, E>(
    state: &AppState,
    access: &Access,
    action: &'static str,
    project: &str,
    owner: &str,
    target_id: Option<&str>,
    op: F,
) -> Result<T, E>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, E>> + Send,
    E: From<ApiError> + Send + 'static,
{
    let guard = take_mutation_slot(owner).map_err(E::from)?;
    let pool = state.pool.clone();
    let access = access.clone();
    let project = project.to_string();
    let target_id = target_id.map(str::to_string);
    let task = tokio::spawn(async move {
        let _guard = guard;
        scope::audit_data(
            &pool,
            &access,
            action,
            &project,
            target_id.as_deref(),
            "attempted",
        )
        .await;
        let outcome = AssertUnwindSafe(op())
            .catch_unwind()
            .await
            .map_err(|_| E::from(ApiError::internal("data mutation task failed")))
            .and_then(|inner| inner);
        let word = if outcome.is_ok() { "ok" } else { "failed" };
        scope::audit_data(&pool, &access, action, &project, target_id.as_deref(), word).await;
        outcome
    });
    match task.await {
        Ok(outcome) => outcome,
        Err(_) => Err(E::from(ApiError::internal("data mutation task failed"))),
    }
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
