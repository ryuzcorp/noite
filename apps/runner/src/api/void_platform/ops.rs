//! Deployments listing, cancel, rollback, and the deploy-gate stubs.
//!
//! Statuses speak the stock CLI's words (`pending`, `uploading`,
//! `migrating`, `prerendering`, `live`, `failed`, `canceled`): the cancel
//! and rollback pickers only offer those, so the target row's own words are
//! translated on the way out. The active deployment rides alongside as
//! `activeDeploymentId`, which is what `void project status` highlights.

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

/// The stock CLI's status words: its cancel picker only offers `pending`,
/// `uploading`, `migrating` and `prerendering`, and its rollback picker only
/// `live`. In-flight rows map onto the picker's words; a superseded
/// deployment that went live and whose bundle stays reactivatable reads
/// `live` too (told apart by `activeDeploymentId`).
fn status_word(status: TargetDeployStatus) -> &'static str {
    match status {
        TargetDeployStatus::Queued => "pending",
        TargetDeployStatus::Building
        | TargetDeployStatus::Checking
        | TargetDeployStatus::Staging => "uploading",
        TargetDeployStatus::Migrating => "migrating",
        TargetDeployStatus::Activating => "prerendering",
        TargetDeployStatus::Serving | TargetDeployStatus::Superseded => "live",
        TargetDeployStatus::Failed => "failed",
        TargetDeployStatus::Cancelled => "canceled",
        TargetDeployStatus::Stopped => "stopped",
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
/// The deployments list's word for one row: like [`status_word`], except a
/// `Superseded` attempt that never served traffic reads `canceled` instead
/// of `live` — its run was replaced before it drove anything, so the CLI's
/// rollback picker (which only offers `live`) must not offer it. `served`
/// is the attempt's marker (`deployment_served`), or true for the current
/// serving row. The refusal paths keep the pure `status_word`: they answer
/// for a closed row whose picker word no longer matters.
fn list_word(status: TargetDeployStatus, served: bool) -> &'static str {
    match status {
        TargetDeployStatus::Superseded if !served => "canceled",
        _ => status_word(status),
    }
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
    // The served marker for the page's superseded rows: an attempt that
    // served before a newer activation replaced it stays a rollback
    // candidate (`live`); one superseded before it ever served reads
    // `canceled` — its run was replaced, and the CLI only offers `live`
    // rows for rollback. The current serving row counts as served without
    // a marker read (it predates the marker table on upgraded installs).
    let non_serving: Vec<String> = rows
        .iter()
        .filter(|(dep_id, _, _, _, _, _)| serving.as_deref() != Some(dep_id.as_str()))
        .map(|(dep_id, _, _, _, _, _)| dep_id.clone())
        .collect();
    let served = crate::deployment_target::served_deployments(&state.pool, &non_serving)
        .await
        .unwrap_or_default();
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
        let word = list_word(status, live || served.contains(&dep_id));
        deployments.push(json!({
             "id": dep_id,
             "status": word,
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
/// Why a cancel stops before the pipeline, in the stock CLI's refusal shape
/// (`{error: "deployment already completed", status}` plus an explanatory
/// `message`). Pure: the handler and the tests share this table, so a new
/// state can never add a silent path.
fn cancel_refusal(status: TargetDeployStatus) -> Option<(&'static str, String)> {
    let message = match status {
        // Still stoppable: the token trip plus the row write below.
        TargetDeployStatus::Queued
        | TargetDeployStatus::Building
        | TargetDeployStatus::Checking
        | TargetDeployStatus::Staging => return None,
        // The D1 migrations already applied, and they only move forward:
        // stopping now would leave the bundle half-migrated.
        TargetDeployStatus::Migrating => {
            "the deployment's migrations already applied (D1 moves forward only); \
             wait for it to finish"
        }
        // The route flip already started: the new generation is about to
        // serve, so only a fresh deploy (or a rollback) replaces it now.
        TargetDeployStatus::Activating => {
            "the deployment is already activating; wait for it to finish"
        }
        // Closed rows: nothing is left to stop.
        TargetDeployStatus::Serving
        | TargetDeployStatus::Superseded
        | TargetDeployStatus::Failed
        | TargetDeployStatus::Cancelled
        | TargetDeployStatus::Stopped => "the deployment already finished",
    };
    Some((status_word(status), message.to_string()))
}

/// Best-effort cancel audit: a failure to append never fails the stop
/// itself (the guarded row write already decided), it only logs. Success
/// and refusal both record, so the audit trail tells a stopped deploy from
/// one the pipeline owned past the point of no return.
async fn audit_cancel(
    pool: &sqlx::SqlitePool,
    access: &Access,
    app_id: &str,
    target_id: &str,
    sha: &str,
    outcome: &str,
) {
    crate::authority::write_audit(
        pool,
        &crate::authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "void.project.cancel".to_string(),
            project_id: Some(app_id.to_string()),
            target_id: Some(target_id.to_string()),
            sha: Some(sha.to_string()),
            scopes: access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
    .ok();
}

/// Cancel an in-flight deployment. Up to and including staging the stop trips
/// the pipeline's token (the run aborts before it activates) and closes the
/// row as cancelled; past that the attempt owns its outcome and the stop is
/// refused in the stock CLI's shape, so the CLI prints "already completed"
/// instead of hanging a running deploy in a cancelled row that then
/// activates anyway. The row write below is the activation backstop:
/// `try_activate` requires `Activating`, and the pipeline's `step()` aborts
/// on a closed row.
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
    if let Some((word, message)) = cancel_refusal(row.status) {
        audit_cancel(
            &state.pool,
            &access,
            &app.id,
            &target.id,
            &row.sha,
            "refused",
        )
        .await;
        return (
            StatusCode::CONFLICT,
            Json(
                json!({ "error": "deployment already completed", "status": word, "message": message }),
            ),
        )
            .into_response();
    }
    // Past the point of no return the run owns the row: a committed
    // activation is already routing, so the stop loses like the states
    // above. A missing token means the run has not registered yet (a queued
    // row the driver has not claimed) or already ended: the guarded row
    // write below decides, not the registry.
    let trip = crate::host::cancel::CANCELS.cancel(&row.id);
    if matches!(trip, crate::host::cancel::CancelOutcome::Committed) {
        audit_cancel(
            &state.pool,
            &access,
            &app.id,
            &target.id,
            &row.sha,
            "refused",
        )
        .await;
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": "deployment already completed", "status": status_word(row.status), "message": "the deployment is already activating; wait for it to finish" })),
        )
            .into_response();
    }
    let tripped = matches!(trip, crate::host::cancel::CancelOutcome::Signalled);
    match transition(
        &state.pool,
        &target.id,
        &row.id,
        row.generation,
        TargetDeployStatus::Cancelled,
        Some("Deployment was canceled"),
    )
    .await
    {
        Ok(TransitionOutcome::Applied) => {
            audit_cancel(&state.pool, &access, &app.id, &target.id, &row.sha, "ok").await;
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "deploymentId": row.id, "status": "canceled", "error": "Deployment was canceled" })),
            )
                .into_response()
        }
        // The stop tripped the run's token but a newer generation won the
        // target between the trip and the write: the trip still took effect
        // (the run cannot activate past its commit point), so the stop
        // answers 200 and the row is force-closed as cancelled — answering
        // 409 "already completed" would lie about a stop that landed.
        Ok(TransitionOutcome::RefusedStale { .. }) if tripped => {
            match crate::deployment_target::force_cancel_attempt(
                &state.pool,
                &row.id,
                "Deployment was canceled",
            )
            .await
            {
                Ok(true) => {
                    audit_cancel(&state.pool, &access, &app.id, &target.id, &row.sha, "ok").await;
                    (
                        StatusCode::OK,
                        Json(json!({ "ok": true, "deploymentId": row.id, "status": "canceled", "error": "Deployment was canceled" })),
                    )
                        .into_response()
                }
                _ => {
                    audit_cancel(
                        &state.pool,
                        &access,
                        &app.id,
                        &target.id,
                        &row.sha,
                        "refused",
                    )
                    .await;
                    stale_cancel_refusal(&state.pool, &row.id).await
                }
            }
        }
        // Lost the race with the pipeline (or a second stop): answer from
        // the row, which is the newer truth.
        Ok(_) => {
            audit_cancel(
                &state.pool,
                &access,
                &app.id,
                &target.id,
                &row.sha,
                "refused",
            )
            .await;
            let current = get_deployment(&state.pool, &row.id)
                .await
                .ok()
                .flatten()
                .map(|row| status_word(row.status))
                .unwrap_or("canceled");
            (
                StatusCode::CONFLICT,
                Json(json!({ "error": "deployment already completed", "status": current })),
            )
                .into_response()
        }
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

/// The row moved underneath a stop whose token trip had already landed (or
/// the force-close lost to it): answer 409 from the row, the newer truth.
async fn stale_cancel_refusal(
    pool: &sqlx::SqlitePool,
    deployment_id: &str,
) -> axum::response::Response {
    let current = get_deployment(pool, deployment_id)
        .await
        .ok()
        .flatten()
        .map(|row| status_word(row.status))
        .unwrap_or("canceled");
    (
        StatusCode::CONFLICT,
        Json(json!({ "error": "deployment already completed", "status": current })),
    )
        .into_response()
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

    /// Every row state speaks the stock CLI's word: the cancel picker only
    /// offers `pending`/`uploading`/`migrating`/`prerendering`, the rollback
    /// picker only `live`.
    #[test]
    fn status_words_match_cli_table() {
        for (status, word) in [
            (TargetDeployStatus::Queued, "pending"),
            (TargetDeployStatus::Building, "uploading"),
            (TargetDeployStatus::Checking, "uploading"),
            (TargetDeployStatus::Staging, "uploading"),
            (TargetDeployStatus::Migrating, "migrating"),
            (TargetDeployStatus::Activating, "prerendering"),
            (TargetDeployStatus::Serving, "live"),
            // The refusal paths keep the pure word; the list refines
            // unserved superseded rows to `canceled` (see below).
            (TargetDeployStatus::Superseded, "live"),
            (TargetDeployStatus::Failed, "failed"),
            (TargetDeployStatus::Cancelled, "canceled"),
            (TargetDeployStatus::Stopped, "stopped"),
        ] {
            assert_eq!(status_word(status), word, "{status:?}");
        }
    }
    /// The list separates served superseded attempts from replaced ones: a
    /// superseded bundle that served stays a `live` rollback candidate,
    /// while one replaced before it ever served reads `canceled` so the
    /// CLI's rollback picker never offers it. Every other state matches
    /// the pure table above.
    #[test]
    fn list_word_marks_only_served_superseded_live() {
        assert_eq!(list_word(TargetDeployStatus::Superseded, true), "live");
        assert_eq!(list_word(TargetDeployStatus::Superseded, false), "canceled");
        assert_eq!(list_word(TargetDeployStatus::Serving, false), "live");
        assert_eq!(list_word(TargetDeployStatus::Failed, true), "failed");
        assert_eq!(list_word(TargetDeployStatus::Queued, false), "pending");
    }

    /// The stoppable set and the refusal set partition the states: up to and
    /// including staging the stop trips the pipeline, past that (or once
    /// closed) it answers the CLI's `already completed` shape with the
    /// picker's word.
    #[test]
    fn cancel_refusals_cover_every_state() {
        for status in [
            TargetDeployStatus::Queued,
            TargetDeployStatus::Building,
            TargetDeployStatus::Checking,
            TargetDeployStatus::Staging,
        ] {
            assert!(cancel_refusal(status).is_none(), "{status:?} stops");
        }
        for (status, word) in [
            (TargetDeployStatus::Migrating, "migrating"),
            (TargetDeployStatus::Activating, "prerendering"),
            (TargetDeployStatus::Serving, "live"),
            (TargetDeployStatus::Superseded, "live"),
            (TargetDeployStatus::Failed, "failed"),
            (TargetDeployStatus::Cancelled, "canceled"),
            (TargetDeployStatus::Stopped, "stopped"),
        ] {
            let (refused_word, message) =
                cancel_refusal(status).unwrap_or_else(|| panic!("{status:?} refuses"));
            assert_eq!(refused_word, word, "{status:?}");
            assert!(!message.is_empty(), "{status:?}");
        }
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
