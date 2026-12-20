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
