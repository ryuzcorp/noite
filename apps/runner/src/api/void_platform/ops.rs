//! Deployments listing, cancel, rollback, and the deploy-gate stubs.
//!
//! Statuses are the target row's own words (`queued`…`serving`, `failed`);
//! the active deployment rides alongside as `activeDeploymentId`, which is
//! what `void project status` highlights.

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    authority::{Access, Scope},
    deployment_target::{
        get_deployment, get_target, transition, TargetDeployStatus, TransitionOutcome,
    },
    models::now_iso,
    AppState,
};

use super::{err, projects::app_scoped, schema::apply_schema};

fn status_word(status: TargetDeployStatus) -> &'static str {
    match status {
        // The CLI's rollback picker only offers `retained` deployments with
        // status `live` (excluding the active one): a superseded deployment
        // went live and its bundle stays reactivatable, so it reads `live`
        // too. The active one is told apart by `activeDeploymentId`.
        TargetDeployStatus::Serving | TargetDeployStatus::Superseded => "live",
        other => other.as_str(),
    }
}

/// The stock CLI only reads these keys from a listed `manifest` (parsed
/// with `JSON.parse`): top-level `type`, `framework`, `revalidate`,
/// `pathRevalidate`, and `live.{bindingName,className}`. Emit only that
/// projection as a JSON string: the stored manifest is unbounded
/// deploy-supplied JSON (notably `vars` build config), so echoing it whole
/// turns every list call into up to 20 full-manifest allocations.
fn project_manifest(stored: &str) -> String {
    let parsed: Value = serde_json::from_str(stored).unwrap_or(Value::Null);
    let mut out = serde_json::Map::new();
    if let Some(obj) = parsed.as_object() {
        for key in ["type", "framework", "revalidate", "pathRevalidate"] {
            if let Some(value) = obj.get(key) {
                out.insert(key.to_string(), value.clone());
            }
        }
        if let Some(live) = obj.get("live").and_then(Value::as_object) {
            let mut slim = serde_json::Map::new();
            for key in ["bindingName", "className"] {
                if let Some(value) = live.get(key) {
                    slim.insert(key.to_string(), value.clone());
                }
            }
            if !slim.is_empty() {
                out.insert("live".to_string(), Value::Object(slim));
            }
        }
    }
    serde_json::to_string(&Value::Object(out)).unwrap_or_else(|_| "{}".to_string())
}
/// `GET /projects/:id/deployments`: the production target's attempts,
/// newest first, with the serving id highlighted.
pub async fn list_deployments_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let target: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT id, serving_deployment_id FROM deployment_target WHERE app_id = ? AND source_ref = 'production'",
    )
    .bind(&app.id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    let Some((target_id, serving)) = target else {
        return (
            StatusCode::OK,
            Json(json!({ "deployments": [], "activeDeploymentId": null })),
        )
            .into_response();
    };
    let rows: Vec<(String, String, String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT d.id, d.sha, d.intent, d.error, d.created_at, d.updated_at FROM target_deployment d \
         WHERE d.target_id = ? ORDER BY d.generation DESC LIMIT 20",
    )
    .bind(&target_id)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    // Scoped to the page: one query for exactly the listed attempts, never
    // the whole table on every request. Only the columns the response
    // reads: digests never leave this handler. The stored manifest is
    // unbounded deploy-supplied JSON, so the read itself is capped: anything
    // over 512 KiB comes back NULL and renders as a JSON null instead of
    // being allocated into the response path.
    let mut metas: std::collections::HashMap<String, (Option<String>, Option<String>)> =
        std::collections::HashMap::new();
    if !rows.is_empty() {
        let mut qb = sqlx::QueryBuilder::new(
            "SELECT deployment_id, client_sha, CASE WHEN length(manifest_json) <= 524288 THEN manifest_json END FROM void_deployment_meta \
             WHERE deployment_id IN (",
        );
        let mut ids = qb.separated(", ");
        for (dep_id, _, _, _, _, _) in &rows {
            ids.push_bind(dep_id);
        }
        ids.push_unseparated(")");
        let query = qb.build_query_as::<(String, Option<String>, Option<String>)>();
        for (id, client_sha, manifest_json) in
            query.fetch_all(&state.pool).await.unwrap_or_default()
        {
            metas.insert(id, (client_sha, manifest_json));
        }
    }
    let mut deployments = Vec::new();
    for (dep_id, sha, _intent, error, created_at, updated_at) in rows {
        let status_row: Option<(String,)> =
            sqlx::query_as("SELECT status FROM target_deployment WHERE id = ?")
                .bind(&dep_id)
                .fetch_optional(&state.pool)
                .await
                .unwrap_or(None);
        let _ = sha;
        // The CLI `JSON.parse`s `manifest` for live-binding restore and the
        // status table (both inside try/catch): emit the bounded projection
        // (`project_manifest`), never the stored whole manifest and never a
        // digest prefix that parses to a number and silently drops fields.
        // An over-cap manifest (or a missing row) reads as null the same way.
        let (client_sha, manifest_json) = metas.remove(&dep_id).unwrap_or((None, None));
        let status = status_row
            .and_then(|(s,)| deployment_status_from_str(&s))
            .unwrap_or(TargetDeployStatus::Failed);
        let live = serving.as_deref() == Some(dep_id.as_str());
        deployments.push(json!({
             "id": dep_id,
             "status": status_word(status),
             "source": "upload",
             "commit": client_sha,
            "manifest": match manifest_json.as_deref().filter(|s| !s.is_empty()) { Some(stored) => Value::String(project_manifest(stored)), None => Value::Null },
             "error_message": error,
             "retained": true,
             "applied_migrations": null,
             "created_at": created_at,
             "deployed_at": if live { Value::String(updated_at) } else { Value::Null },
        }));
    }
    (
        StatusCode::OK,
        Json(json!({ "deployments": deployments, "activeDeploymentId": serving })),
    )
        .into_response()
}

fn deployment_status_from_str(s: &str) -> Option<TargetDeployStatus> {
    Some(match s {
        "queued" => TargetDeployStatus::Queued,
        "building" => TargetDeployStatus::Building,
        "checking" => TargetDeployStatus::Checking,
        "staging" => TargetDeployStatus::Staging,
        "migrating" => TargetDeployStatus::Migrating,
        "activating" => TargetDeployStatus::Activating,
        "serving" => TargetDeployStatus::Serving,
        "superseded" => TargetDeployStatus::Superseded,
        "failed" => TargetDeployStatus::Failed,
        "cancelled" => TargetDeployStatus::Cancelled,
        "stopped" => TargetDeployStatus::Stopped,
        _ => return None,
    })
}

/// Cancel a deployment that has not started driving yet. Past `queued` the
/// pipeline owns the attempt; refusing beats leaving a running deploy in a
/// cancelled row that then activates anyway.
pub async fn cancel_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, deployment_id)): Path<(String, String)>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let row = match get_deployment(&state.pool, deployment_id.trim()).await {
        Ok(Some(row)) => row,
        _ => {
            return err(
                StatusCode::NOT_FOUND,
                "not_found",
                "deployment not found".into(),
            )
        }
    };
    let target = match get_target(&state.pool, &row.target_id).await {
        Ok(Some(target)) if target.app_id == app.id => target,
        _ => {
            return err(
                StatusCode::NOT_FOUND,
                "not_found",
                "deployment not found".into(),
            )
        }
    };
    if row.status != TargetDeployStatus::Queued {
        return err(
            StatusCode::CONFLICT,
            "conflict",
            "deployment already driving; wait for it to finish".into(),
        );
    }
    match transition(
        &state.pool,
        &target.id,
        &row.id,
        row.generation,
        TargetDeployStatus::Cancelled,
        None,
    )
    .await
    {
        Ok(TransitionOutcome::Applied) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "deploymentId": row.id, "status": "cancelled" })),
        )
            .into_response(),
        Ok(_) => err(
            StatusCode::CONFLICT,
            "conflict",
            "deployment already driving; wait for it to finish".into(),
        ),
        Err(e) => {
            tracing::error!(error = %e, "void cancel failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            )
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct RollbackBody {
    #[serde(rename = "deploymentId")]
    deployment_id: Option<String>,
    #[serde(rename = "allowDestructive")]
    allow_destructive: Option<Vec<String>>,
}

/// `POST /projects/:id/rollback {deploymentId}`: resolve the attempt's SHA
/// and roll the production target back to it through the v2 rollback path
/// (pin + reactivate + audit). Only attempts of this project qualify.
pub async fn rollback_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Json(body): Json<RollbackBody>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if body
        .allow_destructive
        .as_ref()
        .is_some_and(|v| !v.is_empty())
    {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "destructive migration approval is not supported on this platform yet".into(),
        );
    }
    let Some(deployment_id) = body.deployment_id.filter(|s| !s.trim().is_empty()) else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "deploymentId is required".into(),
        );
    };
    let row = match get_deployment(&state.pool, deployment_id.trim()).await {
        Ok(Some(row)) => row,
        _ => {
            return err(
                StatusCode::NOT_FOUND,
                "not_found",
                "deployment not found".into(),
            )
        }
    };
    let target = match get_target(&state.pool, &row.target_id).await {
        Ok(Some(target)) if target.app_id == app.id => target,
        _ => {
            return err(
                StatusCode::NOT_FOUND,
                "not_found",
                "deployment not found".into(),
            )
        }
    };
    let _ = target;
    match crate::api::farol_projects::rollback_target(
        &state,
        &access,
        &app.id,
        crate::api::farol_projects::TriggerRollbackBody {
            sha: row.sha.clone(),
        },
    )
    .await
    {
        Ok(attempt) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "deploymentId": attempt.id })),
        )
            .into_response(),
        Err(e) => {
            let message = e.to_string();
            err(StatusCode::CONFLICT, "conflict", message)
        }
    }
}

/// Prerender tokens: the stock CLI prerenders locally for the template's
/// shape; a remote-mode prerender would need platform-side rendering,
/// which stays unwired. Issue a token so local flows proceed; remote
/// mode fails loudly at the render step, not here.
pub async fn prerender_token_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let _app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Err(e) = apply_schema(&state.pool).await {
        tracing::error!(error = %e, "void schema failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "authority unavailable".into(),
        );
    }
    let token: String = {
        let bytes: [u8; 24] = rand::random();
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    };
    let _ = now_iso();
    (
        StatusCode::OK,
        Json(json!({ "token": format!("vpt_{token}") })),
    )
        .into_response()
}

/// External database provisioning is the Hyperdrive path (the CLI only
/// calls it for non-sqlite dialects). Refused, loudly.
pub async fn provision_database_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Json(_body): Json<Value>,
) -> impl IntoResponse {
    let _app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    err(
        StatusCode::NOT_IMPLEMENTED,
        "platform capability unavailable",
        "This Void platform does not provision external databases; use D1.".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_words_match_cli_table() {
        assert_eq!(status_word(TargetDeployStatus::Serving), "live");
        // Superseded bundles stay rollback-eligible: the CLI only offers
        // retained `live` deployments, so they read `live` too.
        assert_eq!(status_word(TargetDeployStatus::Superseded), "live");
        assert_eq!(status_word(TargetDeployStatus::Queued), "queued");
        assert_eq!(status_word(TargetDeployStatus::Failed), "failed");
    }

    #[test]
    fn status_parse_round_trips() {
        for (word, expected) in [
            ("queued", TargetDeployStatus::Queued),
            ("building", TargetDeployStatus::Building),
            ("serving", TargetDeployStatus::Serving),
            ("failed", TargetDeployStatus::Failed),
            ("cancelled", TargetDeployStatus::Cancelled),
        ] {
            assert_eq!(deployment_status_from_str(word), Some(expected));
        }
        assert_eq!(deployment_status_from_str("nope"), None);
    }
}
