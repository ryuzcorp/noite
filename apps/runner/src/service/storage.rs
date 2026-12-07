//! Tenant storage: inventory, D1 preview/write, DO, R2.
//!
//! Every host call here talks to cello or S3, which report both "the object /
//! table / source is missing" and "the backend broke" as `anyhow` strings.
//! `error` classifies the missing cases as 404 and everything else as 500 —
//! the transport-agnostic fix for the old blanket `conflict` (409).

use std::collections::BTreeMap;

use super::apps::app_or_404;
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
/// not-yet-deployed source all read as not-found; anything else is internal.
pub fn error(e: anyhow::Error) -> ApiError {
    let msg = format!("{e:#}");
    if msg.contains("not found")
        || msg.contains("no deployed source")
        || msg.contains("unknown table")
    {
        ApiError::not_found(msg)
    } else {
        ApiError::internal(msg)
    }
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
    let store = crate::host::storage::TargetStore { app: &app, env };
    let _push = state.wal.sync().lock(&app.slug).await;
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
    let store = crate::host::storage::TargetStore { app: &app, env };
    let _push = state.wal.sync().lock(&app.slug).await;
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
    let store = crate::host::storage::TargetStore { app: &app, env };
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
