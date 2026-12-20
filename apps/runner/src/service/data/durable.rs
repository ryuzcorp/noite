//! Tenant Durable Object storage: read-only class probes.
//!
//! One implementation behind the DO REST surface; the error mapping
//! lives in [`super`], shared by every data backend.

use super::error;
use crate::api_error::ApiError;
use crate::host::storage::{self, durable::DoPreview};
use crate::models::Environment;
use crate::service::projects::app_or_404;
use crate::AppState;

pub async fn do_instances(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    class_name: &str,
) -> Result<DoPreview, ApiError> {
    inspect(state, id, env, class_name)
        .await
        .map(|(preview, _)| preview)
}

/// One class probe with its truncation flag: the data-plane inspection
/// behind the typed DO route.
pub async fn inspect(
    state: &AppState,
    id: &str,
    env: Option<&Environment>,
    class_name: &str,
) -> Result<(DoPreview, bool), ApiError> {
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
    .map_err(error)
}
