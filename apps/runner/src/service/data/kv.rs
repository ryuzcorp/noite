//! Tenant KV storage: namespaces, reads, writes, deletes.
//!
//! One implementation behind the KV REST surface; the preview guards
//! live in [`super`], shared by every data backend.

use super::live_env_guard;
use crate::api_error::ApiError;
use crate::data::storage;
use crate::models::Environment;
use crate::service::projects::app_or_404;
use crate::AppState;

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

/// Pure KV key validation, owned by the backend: the REST layer calls this
/// instead of reaching into host. The message is already tenant-safe (it
/// names the key rule, never internals).
pub fn valid_key(key: &str) -> Result<(), &'static str> {
    crate::data::storage::kv::valid_key(key)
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
    let store = crate::data::storage::TargetStore { app: &app, env };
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
    let store = crate::data::storage::TargetStore { app: &app, env };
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
    let store = crate::data::storage::TargetStore { app: &app, env };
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
    let store = crate::data::storage::TargetStore { app: &app, env };
    let _mutation = crate::service::mutation_gate::acquire(&state.pool, &app.id).await?;
    let _live = live_env_guard(&state.procs, &state.pool, &app.id, env).await?;
    storage::kv::kv_delete(&state.config, &state.pool, store, &namespace_id, key)
        .await
        .map_err(kv_error)
}
