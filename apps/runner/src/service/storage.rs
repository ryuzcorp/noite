//! Tenant storage: inventory, D1 preview/write, DO, R2.
//!
//! Every host call here talks to cello or S3, which report both "the object /
//! table / source is missing" and "the backend broke" as `anyhow` strings.
//! `error` classifies the missing cases as 404 and everything else as 500 —
//! the transport-agnostic fix for the old blanket `conflict` (409).

use std::collections::BTreeMap;

use super::projects::app_or_404;
use crate::api_error::ApiError;
use crate::host::storage::{
    self,
    d1::{D1Rows, D1RowsQuery, D1TableSchemaRaw, D1Tables},
    durable::DoPreview,
    r2::{R2File, R2Preview, R2Raw},
    StorageItem,
};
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

pub async fn d1_tables(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    database_id: &str,
) -> Result<D1Tables, ApiError> {
    let app = app_or_404(state, id).await?;
    let store = crate::host::storage::TargetStore { app: &app, env };
    // Serialized per app: materializing the project runs `git checkout -f`
    // on the shared bare repo, and two concurrent checkouts race on its
    // index.lock (one fails with 32603). The same guard a purge holds, so a
    // wipe cannot empty the project out from under a running `cello d1`.
    let _push = state.wal.sync().lock(&app.slug).await;
    storage::d1_tables(&state.config, &state.pool, store, database_id)
        .await
        .map_err(error)
}

pub async fn d1_schema(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    database_id: &str,
    table: &str,
) -> Result<D1TableSchemaRaw, ApiError> {
    let app = app_or_404(state, id).await?;
    let store = crate::host::storage::TargetStore { app: &app, env };
    let _push = state.wal.sync().lock(&app.slug).await;
    storage::d1_schema(&state.config, &state.pool, store, database_id, table)
        .await
        .map_err(error)
}

pub async fn d1_rows(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    database_id: &str,
    query: &D1RowsQuery,
) -> Result<D1Rows, ApiError> {
    let app = app_or_404(state, id).await?;
    let store = crate::host::storage::TargetStore { app: &app, env };
    let _push = state.wal.sync().lock(&app.slug).await;
    storage::d1_rows(&state.config, &state.pool, store, database_id, query)
        .await
        .map_err(error)
}

#[allow(clippy::too_many_arguments)]
pub async fn d1_write(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    database_id: &str,
    op: &str,
    table: &str,
    values: &BTreeMap<String, Option<String>>,
    key: &BTreeMap<String, Option<String>>,
) -> Result<(), ApiError> {
    let app = app_or_404(state, id).await?;
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
    let store = crate::host::storage::TargetStore { app: &app, env };
    let _push = state.wal.sync().lock(&app.slug).await;
    // Slug lock first, environment lock second (see `live_env_guard`).
    let _live = live_env_guard(&state.procs, &state.pool, &app.id, env).await?;
    storage::d1_write(
        &state.config,
        &state.pool,
        store,
        database_id,
        op,
        table,
        values,
        key,
    )
    .await
    .map_err(error)
}

pub async fn d1_delete_rows(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    database_id: &str,
    table: &str,
    keys: &[BTreeMap<String, Option<String>>],
) -> Result<u64, ApiError> {
    let app = app_or_404(state, id).await?;
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
    let store = crate::host::storage::TargetStore { app: &app, env };
    let _push = state.wal.sync().lock(&app.slug).await;
    // Slug lock first, environment lock second (see `live_env_guard`).
    let _live = live_env_guard(&state.procs, &state.pool, &app.id, env).await?;
    storage::d1_delete_rows(&state.config, &state.pool, store, database_id, table, keys)
        .await
        .map_err(error)
}

pub async fn do_instances(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    class_name: &str,
) -> Result<DoPreview, ApiError> {
    let app = app_or_404(state, id).await?;
    let store = crate::host::storage::TargetStore { app: &app, env };
    storage::do_instances(
        &state.config,
        &state.pool,
        store,
        class_name,
        storage::durable::DO_PROBE_CAP,
    )
    .await
    .map(|(preview, _)| preview)
    .map_err(error)
}

pub async fn r2_list(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    bucket: &str,
    prefix: &str,
    cursor: Option<&str>,
    limit: usize,
) -> Result<R2Preview, ApiError> {
    let app = app_or_404(state, id).await?;
    let store = crate::host::storage::TargetStore { app: &app, env };
    storage::r2_list(
        &state.config,
        &state.pool,
        store,
        bucket,
        prefix,
        cursor,
        limit,
    )
    .await
    .map_err(error)
}

pub async fn r2_get(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    bucket: &str,
    key: &str,
) -> Result<R2File, ApiError> {
    let app = app_or_404(state, id).await?;
    let store = crate::host::storage::TargetStore { app: &app, env };
    storage::r2_get(&state.config, &state.pool, store, bucket, key)
        .await
        .map_err(error)
}

pub async fn r2_delete_many(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    bucket: &str,
    keys: &[String],
) -> Result<usize, ApiError> {
    let app = app_or_404(state, id).await?;
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
    // Admission is not the barrier: take the project's mutation gate and
    // re-read the fence row at the backend boundary, so a delete admitted
    // before the fence cannot land after certification. The owned guard is
    // released only when the backend call returns (or fails) inside this
    // task, including when the caller already dropped its wait.
    let _mutation = crate::service::mutation_gate::acquire(&state.pool, &app.id).await?;
    let store = crate::host::storage::TargetStore { app: &app, env };
    // Mutation gate first, environment lock second; teardown takes no gate,
    // so the two orders cannot deadlock.
    let _live = live_env_guard(&state.procs, &state.pool, &app.id, env).await?;
    storage::r2_delete_many(&state.config, &state.pool, store, bucket, keys)
        .await
        .map_err(error)
}

/// Raw object bytes for the download routes (REST only), refusing past
/// `cap`.
pub async fn r2_raw(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    bucket: &str,
    key: &str,
    cap: i64,
) -> Result<R2Raw, ApiError> {
    let app = app_or_404(state, id).await?;
    let store = crate::host::storage::TargetStore { app: &app, env };
    storage::r2_raw(&state.config, &state.pool, store, bucket, key, cap)
        .await
        .map_err(error)
}

/// Object bytes as a stream for the download route (REST only), refusing
/// past `cap`: the bytes never sit whole in the runner.
pub async fn r2_raw_stream(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    bucket: &str,
    key: &str,
    cap: i64,
) -> Result<storage::R2Stream, ApiError> {
    let app = app_or_404(state, id).await?;
    let store = crate::host::storage::TargetStore { app: &app, env };
    storage::r2_get_stream(&state.config, &state.pool, store, bucket, key, cap)
        .await
        .map_err(error)
}

/// Map a KV backend failure: a missing key is 404, everything else is a
/// scrubbed internal (the chain stays in the runner log).
fn kv_error(error: anyhow::Error) -> ApiError {
    let message = format!("{error:#}");
    if message.contains("key not found") || message.contains("not found") {
        ApiError::not_found("key not found")
    } else {
        tracing::warn!(error = %message, "tenant kv backend failure");
        ApiError::internal("data store unavailable")
    }
}

/// KV namespaces bound in the target's deployed config.
pub async fn kv_namespaces(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
) -> Result<Vec<storage::KvBinding>, ApiError> {
    let app = app_or_404(state, id).await?;
    storage::kv_bindings(&state.config, &app, env)
        .await
        .map_err(kv_error)
}

async fn kv_namespace(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    binding: &str,
) -> Result<(crate::models::App, String), ApiError> {
    let app = app_or_404(state, id).await?;
    let bindings = storage::kv_bindings(&state.config, &app, env)
        .await
        .map_err(kv_error)?;
    bindings
        .into_iter()
        .find(|entry| entry.binding == binding)
        .map(|entry| (app, entry.namespace_id))
        .ok_or_else(|| ApiError::not_found("KV namespace not found"))
}

/// One bounded KV listing page.
pub async fn kv_keys(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    binding: &str,
    prefix: &str,
    cursor: &str,
    limit: usize,
) -> Result<storage::kv::KvPage, ApiError> {
    let (app, namespace_id) = kv_namespace(state, id, env, binding).await?;
    let store = crate::host::storage::TargetStore { app: &app, env };
    storage::kv::kv_list(
        &state.config,
        &state.pool,
        store,
        &namespace_id,
        prefix,
        cursor,
        limit,
    )
    .await
    .map_err(kv_error)
}

/// One key's raw bytes.
pub async fn kv_get(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    binding: &str,
    key: &str,
) -> Result<Vec<u8>, ApiError> {
    let (app, namespace_id) = kv_namespace(state, id, env, binding).await?;
    let store = crate::host::storage::TargetStore { app: &app, env };
    storage::kv::kv_get(&state.config, &state.pool, store, &namespace_id, key)
        .await
        .map_err(kv_error)
}

/// Write one key. Takes the project's mutation gate and preview environment
/// lock inside the caller's audited mutation task.
pub async fn kv_put(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    binding: &str,
    key: &str,
    value: &[u8],
) -> Result<(), ApiError> {
    let (app, namespace_id) = kv_namespace(state, id, env, binding).await?;
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
    let store = crate::host::storage::TargetStore { app: &app, env };
    let _mutation = crate::service::mutation_gate::acquire(&state.pool, &app.id).await?;
    let _live = live_env_guard(&state.procs, &state.pool, &app.id, env).await?;
    storage::kv::kv_put(&state.config, &state.pool, store, &namespace_id, key, value)
        .await
        .map_err(kv_error)
}

/// Delete one key. Same guards and fence as [`kv_put`].
pub async fn kv_delete(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    binding: &str,
    key: &str,
) -> Result<(), ApiError> {
    let (app, namespace_id) = kv_namespace(state, id, env, binding).await?;
    crate::service::fence::require_writable(&state.pool, &app.id).await?;
    let store = crate::host::storage::TargetStore { app: &app, env };
    let _mutation = crate::service::mutation_gate::acquire(&state.pool, &app.id).await?;
    let _live = live_env_guard(&state.procs, &state.pool, &app.id, env).await?;
    storage::kv::kv_delete(&state.config, &state.pool, store, &namespace_id, key)
        .await
        .map_err(kv_error)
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
