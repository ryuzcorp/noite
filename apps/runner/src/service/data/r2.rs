//! Tenant R2 storage: listings, reads, deletes, raw downloads.
//!
//! One implementation behind the R2 REST surface; the error mapping and
//! the preview guards live in [`super`], shared by every data backend.

use super::{error, live_env_guard};
use crate::api_error::ApiError;
use crate::host::storage::{
    self,
    r2::{R2File, R2Preview, R2Raw},
};
use crate::models::Environment;
use crate::service::projects::app_or_404;
use crate::AppState;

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

/// Dashboard contract constants, re-exported so the REST layer validates
/// against the same values the backend enforces without importing host.
pub const RAW_CAP: i64 = crate::host::storage::r2::R2_RAW_CAP;
pub const LIST_PAGE_LIMIT: usize = crate::host::storage::r2::R2_PAGE_LIMIT;
pub const DELETE_LIMIT: usize = crate::host::storage::r2::R2_DELETE_LIMIT;

/// Pure R2 address validation, owned by the backend: the REST layer calls
/// these instead of reaching into host.
pub fn bucket_ok(bucket: &str) -> bool {
    crate::host::storage::r2::r2_bucket_ok(bucket)
}

/// Pure R2 address validation, owned by the backend: the REST layer calls
/// these instead of reaching into host.
pub fn key_ok(key: &str) -> bool {
    crate::host::storage::r2::r2_key_ok(key)
}

/// Pure R2 address validation, owned by the backend: the REST layer calls
/// these instead of reaching into host.
pub fn prefix_ok(prefix: &str) -> bool {
    crate::host::storage::r2::r2_prefix_ok(prefix)
}

/// Pure R2 content-type validation, owned by the backend: the REST layer
/// calls this instead of reaching into host.
pub fn header_ok(value: &str) -> bool {
    crate::host::storage::r2::r2_header_ok(value)
}

/// Directory uploads spool into: the work volume, never the repo. The REST
/// layer computes the path through here instead of reaching into host.
pub fn spool_dir(state: &AppState) -> std::path::PathBuf {
    crate::host::exec::work_root(&state.config).join("r2-upload")
}

/// Write one spooled R2 object: the backend half of the upload route. The
/// caller (REST) owns the spool and the audit lifecycle; this owns the
/// backend call and its error mapping.
pub async fn put_object(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    bucket: &str,
    key: &str,
    content_type: Option<&str>,
    dest: &std::path::Path,
) -> Result<(), ApiError> {
    let app = app_or_404(state, id).await?;
    let store = crate::host::storage::TargetStore { app: &app, env };
    storage::r2_put(
        &state.config,
        &state.pool,
        store,
        bucket,
        key,
        content_type,
        dest,
    )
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
