//! Operator session exchange, status, and logout.
//!
//! Upstream elevates a full API session to a one-hour `aud: operator`
//! session bound to the API origin. Noite's equivalent API sessions are its
//! grant bearers (including Void browser-login grants) and passkey `ns_`
//! session tokens; elevation requires a live operator principal holding
//! instance-admin standing. The elevated token is an ordinary instance-admin
//! grant (`nt_...`) recorded in `void_operator_session` so logout and role
//! changes revoke it synchronously through the same authority lookups every
//! other route uses.

use axum::{
    extract::{Extension, State},
    http::StatusCode,
    response::IntoResponse,
};
use chrono::{SecondsFormat, Utc};
use serde_json::json;

use crate::authority::{self, NewGrant, Resource, Scope};
use crate::models;
use crate::AppState;

use super::{
    bearer_from_headers, err_json, shared, OperatorAuth, OperatorBody, OPERATOR_SESSION_LABEL,
};

const SESSION_SECONDS: i64 = 60 * 60;
const SESSION_AUDIT_ACTION: &str = "operator.session.create";

fn internal_error() -> axum::response::Response {
    err_json(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        "The operator request failed. Inspect platform events before retrying a mutation.",
    )
}

/// `POST /operator/v1/session`: exchange an API session bearer for a
/// short-lived operator session token.
pub(super) async fn create_session(
    State(state): State<AppState>,
    Extension(_body): Extension<OperatorBody>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let Some(token) = bearer_from_headers(&headers) else {
        return err_json(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "A full platform login session is required to create an operator session.",
        );
    };
    let principal_id = if token.starts_with("ns_") {
        match authority::load_session(&state.pool, &token).await {
            Ok(Some(session)) => session.principal_id,
            Ok(None) => {
                return err_json(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "The login session was revoked. Sign in again.",
                )
            }
            Err(error) => {
                tracing::error!(error = %error, "operator session lookup failed");
                return internal_error();
            }
        }
    } else {
        match authority::authenticate(&state.pool, &token).await {
            Ok(Some(access)) => {
                if !matches!(access.resource, Resource::Instance) {
                    return err_json(
                        StatusCode::UNAUTHORIZED,
                        "unauthorized",
                        "A full platform login session is required to create an operator session.",
                    );
                }
                match authority::get_grant(&state.pool, &access.grant_id).await {
                    Ok(Some(meta)) if meta.label == OPERATOR_SESSION_LABEL => {
                        // An operator session is not an API session: existing
                        // operator tokens cannot mint replacements.
                        return err_json(
                            StatusCode::UNAUTHORIZED,
                            "unauthorized",
                            "A full platform login session is required to create an operator session.",
                        );
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::error!(error = %error, "operator grant lookup failed");
                        return internal_error();
                    }
                }
                access.principal_id
            }
            Ok(None) => {
                return err_json(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "A full platform login session is required to create an operator session.",
                )
            }
            Err(error) => {
                tracing::error!(error = %error, "operator bearer lookup failed");
                return internal_error();
            }
        }
    };
    let principal = match shared::get_principal(&state.pool, &principal_id).await {
        Ok(Some(principal)) => principal,
        Ok(None) => {
            return err_json(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "The login session was revoked. Sign in again.",
            )
        }
        Err(error) => {
            tracing::error!(error = %error, "operator principal lookup failed");
            return internal_error();
        }
    };
    match shared::principal_admin_standing(&state.pool, &principal_id).await {
        Ok(true) => {}
        Ok(false) => {
            return err_json(
                StatusCode::FORBIDDEN,
                "forbidden",
                "An active administrator account is required.",
            )
        }
        Err(error) => {
            tracing::error!(error = %error, "operator admin standing lookup failed");
            return internal_error();
        }
    }
    let now = Utc::now();
    let expires_at = (now + chrono::Duration::seconds(SESSION_SECONDS))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let created_at = models::now_iso();
    let session_id = models::new_id();
    let mut tx = match authority::begin_immediate(&state.pool).await {
        Ok(tx) => tx,
        Err(error) => {
            tracing::error!(error = %error, "operator session transaction failed");
            return internal_error();
        }
    };
    let (meta, bearer) = match authority::create_grant(
        &mut *tx,
        &NewGrant {
            principal_id: principal_id.clone(),
            label: OPERATOR_SESSION_LABEL.to_string(),
            scopes: vec![Scope::InstanceAdmin],
            resource: Resource::Instance,
            expires_at: Some(expires_at.clone()),
        },
    )
    .await
    {
        Ok(grant) => grant,
        Err(error) => {
            tracing::error!(error = %error, "operator session grant mint failed");
            let _ = tx.rollback().await;
            return internal_error();
        }
    };
    if let Err(error) = sqlx::query(
        "INSERT INTO void_operator_session \
         (id, principal_id, grant_id, expires_at, created_at, revoked_at) \
         VALUES (?, ?, ?, ?, ?, NULL)",
    )
    .bind(&session_id)
    .bind(&principal_id)
    .bind(&meta.id)
    .bind(&expires_at)
    .bind(&created_at)
    .execute(&mut *tx)
    .await
    {
        tracing::error!(error = %error, "operator session row insert failed");
        let _ = tx.rollback().await;
        return internal_error();
    }
    if let Err(error) = authority::write_audit(
        &mut *tx,
        &authority::AuditEntry {
            actor_id: principal_id.clone(),
            grant_id: meta.id.clone(),
            action: SESSION_AUDIT_ACTION.to_string(),
            project_id: None,
            target_id: None,
            sha: None,
            scopes: vec![Scope::InstanceAdmin],
            outcome: "ok".to_string(),
        },
    )
    .await
    {
        tracing::error!(error = %error, "operator session audit write failed");
        let _ = tx.rollback().await;
        return internal_error();
    }
    if let Err(error) = tx.commit().await {
        tracing::error!(error = %error, "operator session commit failed");
        return internal_error();
    }
    let login = shared::login_for(&principal.display, &principal.id);
    (
        StatusCode::OK,
        axum::Json(json!({
            "apiVersion": 1,
            "token": bearer,
            "expiresAt": expires_at,
            "user": {
                "id": principal_id,
                "login": login,
                "role": "admin",
            },
        })),
    )
        .into_response()
}

/// `GET /operator/v1/session`: identity, expiry, and platform capabilities.
pub(super) async fn get_session(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
) -> impl IntoResponse {
    let expires_at: Option<String> = sqlx::query_scalar(
        "SELECT expires_at FROM void_operator_session WHERE id = ? AND revoked_at IS NULL",
    )
    .bind(&auth.session_id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    let Some(expires_at) = expires_at else {
        return err_json(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "The operator session has expired or was revoked.",
        );
    };
    (
        StatusCode::OK,
        axum::Json(json!({
            "apiVersion": 1,
            "expiresAt": expires_at,
            "user": {
                "id": auth.access.principal_id,
                "login": auth.login,
                "role": "admin",
            },
            "capabilities": shared::capabilities_json(&state),
            // Noite is a connected self-hosted platform, not a Void-hosted
            // Cloudflare installation: there are no hosted platform workers
            // to operate (the workers family answers a structured 501).
            "hostedWorkerOperations": false,
        })),
    )
        .into_response()
}

/// `POST /operator/v1/session/logout`: revoke the current operator token.
pub(super) async fn logout(
    State(state): State<AppState>,
    Extension(auth): Extension<OperatorAuth>,
) -> impl IntoResponse {
    let now = models::now_iso();
    let mut tx = match authority::begin_immediate(&state.pool).await {
        Ok(tx) => tx,
        Err(error) => {
            tracing::error!(error = %error, "operator logout transaction failed");
            return internal_error();
        }
    };
    if let Err(error) = authority::revoke_grant(&mut *tx, &auth.access.grant_id).await {
        tracing::error!(error = %error, "operator logout grant revoke failed");
        let _ = tx.rollback().await;
        return internal_error();
    }
    if let Err(error) = sqlx::query(
        "UPDATE void_operator_session SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL",
    )
    .bind(&now)
    .bind(&auth.session_id)
    .execute(&mut *tx)
    .await
    {
        tracing::error!(error = %error, "operator logout session revoke failed");
        let _ = tx.rollback().await;
        return internal_error();
    }
    if let Err(error) = authority::write_audit(
        &mut *tx,
        &authority::AuditEntry {
            actor_id: auth.access.principal_id.clone(),
            grant_id: auth.access.grant_id.clone(),
            action: "operator.session.revoke".to_string(),
            project_id: None,
            target_id: None,
            sha: None,
            scopes: auth.access.scopes.clone(),
            outcome: "ok".to_string(),
        },
    )
    .await
    {
        tracing::error!(error = %error, "operator logout audit write failed");
        let _ = tx.rollback().await;
        return internal_error();
    }
    if let Err(error) = tx.commit().await {
        tracing::error!(error = %error, "operator logout commit failed");
        return internal_error();
    }
    (StatusCode::OK, axum::Json(json!({ "ok": true }))).into_response()
}
