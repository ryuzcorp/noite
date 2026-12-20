//! Tenant D1 storage: tables, schemas, rows, curated writes, row deletes.
//!
//! One implementation behind the D1 REST surface; the error mapping and
//! the preview guards live in [`super`], shared by every data backend.

use std::collections::BTreeMap;

use super::{error, live_env_guard};
use crate::api_error::ApiError;
use crate::host::storage::{
    self,
    d1::{D1Rows, D1RowsQuery, D1TableSchemaRaw, D1Tables},
};
use crate::models::Environment;
use crate::service::projects::app_or_404;
use crate::AppState;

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
