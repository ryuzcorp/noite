//! Void secrets are tenant env vars (production scope): they flow into the
//! build, the release command and the fleet on the next deploy. Names only
//! in audit and logs, never values (same posture as the deploy log).

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;

use crate::{
    authority::{Access, Scope},
    service, AppState,
};

use super::{
    err,
    projects::{app_or_404, check},
};

pub async fn list_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let app = match app_or_404(&state.pool, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Err(res) = check(&access, Scope::ProjectDeploy, &app.id) {
        return res;
    }
    match service::env::list(&state, &app.id).await {
        Ok(vars) => (
            StatusCode::OK,
            Json(
                vars.iter()
                    .map(|v| serde_json::json!({ "name": v.name }))
                    .collect::<Vec<_>>(),
            ),
        )
            .into_response(),
        Err(e) => err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            format!("secret list failed: {e}"),
        ),
    }
}

#[derive(Deserialize)]
pub struct PutBody {
    value: Option<serde_json::Value>,
}

pub async fn put_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, name)): Path<(String, String)>,
    Json(body): Json<PutBody>,
) -> impl IntoResponse {
    let app = match app_or_404(&state.pool, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Err(res) = check(&access, Scope::ProjectDeploy, &app.id) {
        return res;
    }
    let Some(value) = body.value.and_then(|v| match v {
        serde_json::Value::String(s) => Some(s),
        _ => None,
    }) else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "value must be a string".into(),
        );
    };
    match service::env::set(&state, &app.id, name.trim(), &value).await {
        Ok(canonical) => {
            // The secret name rides in `target_id`: names in audit and logs,
            // never values (same posture as the deploy log).
            crate::authority::write_audit(
                &state.pool,
                &crate::authority::AuditEntry {
                    actor_id: access.principal_id.clone(),
                    grant_id: access.grant_id.clone(),
                    action: "void.secret.put".to_string(),
                    project_id: Some(app.id.clone()),
                    target_id: Some(canonical.clone()),
                    sha: None,
                    scopes: access.scopes.clone(),
                    outcome: "ok".to_string(),
                },
            )
            .await
            .ok();
            (
                StatusCode::OK,
                Json(serde_json::json!({ "ok": true, "name": canonical })),
            )
                .into_response()
        }
        Err(e) => err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("secret put failed: {e}"),
        ),
    }
}

pub async fn delete_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, name)): Path<(String, String)>,
) -> impl IntoResponse {
    let app = match app_or_404(&state.pool, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    if let Err(res) = check(&access, Scope::ProjectDeploy, &app.id) {
        return res;
    }
    match service::env::delete(&state, &app.id, name.trim()).await {
        Ok(()) => {
            crate::authority::write_audit(
                &state.pool,
                &crate::authority::AuditEntry {
                    actor_id: access.principal_id.clone(),
                    grant_id: access.grant_id.clone(),
                    action: "void.secret.delete".to_string(),
                    project_id: Some(app.id.clone()),
                    target_id: Some(name.trim().to_string()),
                    sha: None,
                    scopes: access.scopes.clone(),
                    outcome: "ok".to_string(),
                },
            )
            .await
            .ok();
            (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response()
        }
        Err(e) => err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("secret delete failed: {e}"),
        ),
    }
}
