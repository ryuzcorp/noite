//! Deploy history (thin adapters over `service::deploys`) plus the live SSE
//! stream.
use std::time::Duration;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

use crate::api::operator::sse::poll_stream;
use crate::db;
use crate::service;
use crate::AppState;

/// Rollback to a previous successful deploy sha: re-runs the pipeline at
/// the old tip bundle (bundles are immutable per-sha). 202 immediately;
/// progress follows on the deploys stream.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RollbackBody {
    sha: String,
    /// One preview environment's history; absent/empty is production.
    #[serde(default)]
    environment_id: Option<String>,
    /// The caller's role in the app (a preview target needs `push`, the way
    /// `environments.deploy` does). The query carries it too; the body is the
    /// shape the UI and the tests use.
    #[serde(default)]
    role: Option<String>,
}

pub async fn rollback(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<super::environments::RoleQuery>,
    Json(body): Json<RollbackBody>,
) -> impl IntoResponse {
    service::deploys::rollback(
        &state,
        &id,
        &body.sha,
        body.environment_id.as_deref().filter(|env| !env.is_empty()),
        q.role.as_deref().or(body.role.as_deref()),
    )
    .await
    .map(|(deploy_id, sha)| Json(json!({ "ok": true, "sha": sha, "deployId": deploy_id })))
}

/// Deploy one branch's current tip to production, once: the production
/// branch (and its automatic tip deploy) stays unchanged. 202 immediately;
/// progress follows on the deploys stream.
#[derive(serde::Deserialize)]
pub struct DeployBranchBody {
    /// A branch name (`main`) or its full ref (`refs/heads/main`).
    #[serde(rename = "ref")]
    reference: String,
    /// The caller's role in the app; the deploy needs `push`.
    #[serde(default)]
    role: Option<String>,
}

pub async fn deploy_branch(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<super::environments::RoleQuery>,
    Json(body): Json<DeployBranchBody>,
) -> impl IntoResponse {
    service::deploys::deploy_branch(
        &state,
        &id,
        &body.reference,
        q.role.as_deref().or(body.role.as_deref()),
    )
    .await
    .map(|(deploy_id, sha)| {
        (
            StatusCode::ACCEPTED,
            Json(json!({ "ok": true, "sha": sha, "deployId": deploy_id })),
        )
    })
}

/// `?environmentId=` — one preview environment's history; absent is
/// production's.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeployQuery {
    #[serde(default)]
    pub environment_id: Option<String>,
}

pub async fn list_deploys(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<DeployQuery>,
) -> impl IntoResponse {
    service::deploys::list(&state, &id, q.environment_id.as_deref())
        .await
        .map(Json)
}

/// One deploy's full build log (T1.7). The stream omits finished rows' logs,
/// so the UI fetches them here when a "Build logs" tab opens. Finished
/// deploys never change, so callers may cache this forever.
pub async fn deploy_log(
    State(state): State<AppState>,
    Path((id, deploy_id)): Path<(String, String)>,
) -> impl IntoResponse {
    service::deploys::log(&state, &id, &deploy_id)
        .await
        .map(|log| Json(json!({ "log": log })))
}

/// Stop an in-flight deploy (the Deployments tab's Stop button): 200 once the
/// run is signalled (or, for a run the runner no longer holds, once its row is
/// closed), 409 when the deploy already finished.
pub async fn cancel_deploy(
    State(state): State<AppState>,
    Path((id, deploy_id)): Path<(String, String)>,
) -> impl IntoResponse {
    service::deploys::cancel(&state, &id, deploy_id.trim())
        .await
        .map(|()| Json(json!({ "ok": true })))
}

/// Deploy history as server-sent events: one JSON array per message, sent
/// only when the snapshot changed (plus keep-alive comments). Ends when the
/// client disconnects.
pub async fn list_deploys_stream(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<DeployQuery>,
) -> Response {
    let app = match service::projects::app_or_404(&state, &id).await {
        Ok(app) => app,
        Err(e) => return e.into_response(),
    };
    let pool = state.pool.clone();
    let app_id = app.id.clone();
    let env_id = q.environment_id;
    poll_stream("deploys", Duration::from_secs(2), move || {
        let pool = pool.clone();
        let app_id = app_id.clone();
        let env_id = env_id.clone();
        async move {
            let rows = match db::list_deploys_lean(&pool, &app_id, env_id.as_deref()).await {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::warn!(error = %e, "deploys stream: skipping failed snapshot");
                    return None;
                }
            };
            // A blank event would paint a fake empty history; skip the tick
            // instead so the next one retries.
            match serde_json::to_string(&rows) {
                Ok(json) => Some(json),
                Err(e) => {
                    tracing::warn!(error = %e, "deploys stream: dropping unserializable snapshot");
                    None
                }
            }
        }
    })
}
