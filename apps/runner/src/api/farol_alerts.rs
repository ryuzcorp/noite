//! Project error alerts: `GET`/`PUT /api/v1/projects/{project_id}/alerts`.
//!
//! Reads need `project:read`, writes need `project:deploy`. The response is
//! the effective setting plus the resolved default recipients and the reason
//! when alerts are unavailable (no SMTP relay, or no recipients). Enabling
//! without the operator SMTP relay is a 409 with the reason.

use axum::{
    extract::{Extension, Path, State},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::Deserialize;

use crate::api_error::ApiError;
use crate::authority::{self, Access, Scope};
use crate::models::App;
use crate::service;
use crate::service::error_alerts::AlertsView;
use crate::AppState;

/// `PUT .../alerts` body: the project's switch and explicit recipients.
/// `recipients: []` resets to the instance admin defaults.
#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AlertsBody {
    pub enabled: bool,
    #[serde(default)]
    pub recipients: Vec<String>,
}

async fn scoped_app(
    state: &AppState,
    access: &Access,
    project: &str,
    scope: Scope,
) -> Result<App, ApiError> {
    super::farol_projects::resolve_scoped_project(
        &state.pool,
        access,
        project,
        |access, canonical| {
            if access.allows(scope, Some(canonical), None) {
                Ok(())
            } else {
                Err(ApiError::forbidden("grant does not allow this project"))
            }
        },
    )
    .await
}

async fn audit_update(state: &AppState, access: &Access, app_id: &str, outcome: &str) {
    if let Err(error) = authority::write_audit(
        &state.pool,
        &authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "alerts.settings".to_string(),
            project_id: Some(app_id.to_string()),
            target_id: None,
            sha: None,
            scopes: access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
    {
        tracing::warn!(%error, "error alerts settings audit write failed");
    }
}

/// Read the project's error alert setting.
pub async fn get_alerts(
    state: &AppState,
    access: &Access,
    project: &str,
) -> Result<AlertsView, ApiError> {
    let app = scoped_app(state, access, project, Scope::ProjectRead).await?;
    service::error_alerts::view(state, &app.id).await
}

/// Replace the project's error alert setting.
pub async fn put_alerts(
    state: &AppState,
    access: &Access,
    project: &str,
    enabled: bool,
    recipients: &[String],
) -> Result<AlertsView, ApiError> {
    let app = scoped_app(state, access, project, Scope::ProjectDeploy).await?;
    match service::error_alerts::update(state, &app.id, enabled, recipients).await {
        Ok(view) => {
            audit_update(state, access, &app.id, "ok").await;
            Ok(view)
        }
        Err(error) => {
            audit_update(state, access, &app.id, "failed").await;
            Err(error)
        }
    }
}

#[utoipa::path(
    get,
    path = "/api/v1/projects/{project_id}/alerts",
    params(("project_id" = String, Path, description = "Project id or slug")),
    responses(
        (status = 200, description = "Project error alert setting", body = AlertsView),
        (status = 403, description = "Denied: missing project:read"),
        (status = 404, description = "Project not found")
    ),
    security(("grant" = []))
)]
async fn get_alerts_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
) -> Response {
    match get_alerts(&state, &access, &project_id).await {
        Ok(view) => Json(view).into_response(),
        Err(error) => error.into_response(),
    }
}

#[utoipa::path(
    put,
    path = "/api/v1/projects/{project_id}/alerts",
    params(("project_id" = String, Path, description = "Project id or slug")),
    request_body = AlertsBody,
    responses(
        (status = 200, description = "Updated project error alert setting", body = AlertsView),
        (status = 400, description = "Invalid body or recipient address"),
        (status = 403, description = "Denied: missing project:deploy"),
        (status = 404, description = "Project not found"),
        (status = 409, description = "Email is not configured on this runner")
    ),
    security(("grant" = []))
)]
async fn put_alerts_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(project_id): Path<String>,
    bytes: axum::body::Bytes,
) -> Response {
    // Scope before body validation: an unauthorized caller reads 403 whether
    // or not the body parses.
    if let Err(error) = scoped_app(&state, &access, &project_id, Scope::ProjectDeploy).await {
        return error.into_response();
    }
    let body: AlertsBody = match serde_json::from_slice(&bytes) {
        Ok(body) => body,
        Err(_) => {
            return ApiError::bad(
                "a JSON body such as {\"enabled\":true,\"recipients\":[]} is required",
            )
            .into_response()
        }
    };
    match put_alerts(&state, &access, &project_id, body.enabled, &body.recipients).await {
        Ok(view) => Json(view).into_response(),
        Err(error) => error.into_response(),
    }
}

/// v2 route table for project error alerts.
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new().farol_route(
        "/projects/{project_id}/alerts",
        get(get_alerts_handler).put(put_alerts_handler),
    )
}

/// OpenAPI surface of this module.
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(get_alerts_handler, put_alerts_handler),
    components(schemas(AlertsView, AlertsBody))
)]
pub(super) struct AlertsApi;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::grants::{self, NewGrant};
    use crate::authority::Resource;
    use crate::config::SmtpSecurity;
    use crate::models::new_id;
    use axum::body::Body;
    use axum::http::{Request as AxumRequest, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    async fn grant_bearer(pool: &sqlx::SqlitePool, scopes: &[Scope], resource: Resource) -> String {
        let principal = new_id();
        authority::create_principal(pool, &principal, "operator", "test")
            .await
            .expect("seed principal");
        let (_, bearer) = grants::create_grant(
            pool,
            &NewGrant {
                principal_id: principal,
                label: "test".into(),
                scopes: scopes.to_vec(),
                resource,
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        bearer
    }

    fn with_smtp(config: &mut crate::config::Config) {
        config.void_proxy.smtp_host = "127.0.0.1".into();
        config.void_proxy.smtp_security = SmtpSecurity::None;
        config.void_proxy.email_domain = "mail.noite.example".into();
    }

    async fn send(
        h: &Harness,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = AxumRequest::builder().method(method).uri(path);
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let body = match body {
            Some(body) => {
                builder = builder.header("content-type", "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let response = h
            .router
            .clone()
            .oneshot(builder.body(body).expect("request"))
            .await
            .expect("router");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn seed_verified_destination(pool: &sqlx::SqlitePool, project_id: &str, address: &str) {
        let now = crate::models::now_iso();
        sqlx::query(
            "INSERT INTO email_destination (id, project_id, address, status, created_at) \
             VALUES (?, ?, ?, 'verified', ?)",
        )
        .bind(new_id())
        .bind(project_id)
        .bind(address)
        .bind(&now)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_admin(pool: &sqlx::SqlitePool, email: &str) {
        let now = crate::models::now_iso();
        let principal = new_id();
        let user = new_id();
        sqlx::query("INSERT INTO principal (id, kind, display, created_at) VALUES (?, 'operator', 'Admin', ?)")
            .bind(&principal).bind(&now).execute(pool).await.unwrap();
        sqlx::query(
            "INSERT INTO identity_user (id, email, created_at, updated_at) VALUES (?, ?, ?, ?)",
        )
        .bind(&user)
        .bind(email)
        .bind(&now)
        .bind(&now)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO principal_identity (principal_id, identity_user_id, created_at) VALUES (?, ?, ?)")
            .bind(&principal).bind(&user).bind(&now).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO entitlement (id, principal_id, scopes, resource_type, created_at) VALUES (?, ?, '[\"instance:admin\"]', 'instance', ?)")
            .bind(new_id()).bind(&principal).bind(&now).execute(pool).await.unwrap();
    }

    #[tokio::test]
    async fn auth_scope_and_validation() {
        let h = Harness::new().await;
        let app = h.seed_app("alerts-api").await;
        let path = format!("/api/v1/projects/{}/alerts", app.id);
        let reader = grant_bearer(
            &h.state.pool,
            &[Scope::ProjectRead],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let deployer = grant_bearer(
            &h.state.pool,
            &[Scope::ProjectRead, Scope::ProjectDeploy],
            Resource::Project {
                project_id: app.id.clone(),
            },
        )
        .await;
        let other = grant_bearer(
            &h.state.pool,
            &[Scope::ProjectRead, Scope::ProjectDeploy],
            Resource::Project {
                project_id: "other-project".into(),
            },
        )
        .await;

        // Missing or invalid bearer is 401.
        let (status, body) = send(&h, "GET", &path, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        let (status, _) = send(&h, "GET", &path, Some("nonsense"), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Read needs project:read on this project; a grant for another project
        // is 403 whether or not the project exists.
        let (status, body) = send(&h, "GET", &path, Some(&reader), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, _) = send(&h, "GET", &path, Some(&other), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let missing = "/api/v1/projects/does-not-exist/alerts";
        let (status, _) = send(&h, "GET", missing, Some(&other), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "no existence oracle");
        // An instance-scoped reader gets 404 for an unknown project.
        let instance_reader =
            grant_bearer(&h.state.pool, &[Scope::ProjectRead], Resource::Instance).await;
        let (status, _) = send(&h, "GET", missing, Some(&instance_reader), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Without SMTP the GET reports the setting disabled with the reason.
        let (status, body) = send(&h, "GET", &path, Some(&reader), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["enabled"], false);
        assert_eq!(body["smtpConfigured"], false);
        assert_eq!(body["usesDefaultRecipients"], true);
        let reason = body["disabledReason"].as_str().expect("disabled reason");
        assert!(reason.contains("NOITE_SMTP_HOST"), "{reason}");
        assert!(reason.contains("NOITE_EMAIL_DOMAIN"), "{reason}");

        // Writes need project:deploy.
        let (status, _) = send(
            &h,
            "PUT",
            &path,
            Some(&reader),
            Some(r#"{"enabled":false,"recipients":[]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Enabling without SMTP is a 409 with the reason.
        let (status, body) = send(
            &h,
            "PUT",
            &path,
            Some(&deployer),
            Some(r#"{"enabled":true,"recipients":["ops@example.com"]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "email_not_configured");
        assert!(body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("NOITE_SMTP_HOST"));

        // Body validation: bad JSON, missing enabled, unknown field, bad
        // recipients, too many recipients.
        for body in [
            "not json",
            "{}",
            r#"{"enabled":true,"recipients":["ops@example.com"],"extra":1}"#,
            r#"{"enabled":true,"recipients":"ops@example.com"}"#,
            r#"{"enabled":false,"recipients":["not-an-address"]}"#,
            r#"{"enabled":false,"recipients":["ops@example.com\r\nBcc: x@example.com"]}"#,
        ] {
            let (status, _) = send(&h, "PUT", &path, Some(&deployer), Some(body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "body {body}");
        }
        let too_many: Vec<String> = (0..=crate::email::MAX_RECIPIENTS)
            .map(|i| format!("user{i}@example.com"))
            .collect();
        let body = json!({"enabled": false, "recipients": too_many}).to_string();
        let (status, _) = send(&h, "PUT", &path, Some(&deployer), Some(&body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // A PUT to another project's path is refused by scope before body.
        let (status, _) = send(&h, "PUT", &path, Some(&other), Some("not json")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // An unverified external address is refused by name.
        seed_verified_destination(&h.state.pool, &app.id, "ops@example.com").await;
        let (status, body) = send(
            &h,
            "PUT",
            &path,
            Some(&deployer),
            Some(r#"{"enabled":false,"recipients":["ops@example.com","stranger@example.com"]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "recipient_not_verified");
        assert!(body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("stranger@example.com"));

        // Disabling without SMTP is allowed and persists.
        let (status, body) = send(
            &h,
            "PUT",
            &path,
            Some(&deployer),
            Some(r#"{"enabled":false,"recipients":["ops@example.com"]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["enabled"], false);
        assert_eq!(body["recipients"], json!(["ops@example.com"]));
        h.finish().await;
    }

    #[tokio::test]
    async fn smtp_enabled_round_trip_and_default_recipients() {
        let h = Harness::with_config(with_smtp).await;
        let app = h.seed_app("alerts-smtp").await;
        let path = format!("/api/v1/projects/{}/alerts", app.id);
        let admin = grant_bearer(
            &h.state.pool,
            &[
                Scope::ProjectRead,
                Scope::ProjectDeploy,
                Scope::InstanceAdmin,
            ],
            Resource::Instance,
        )
        .await;
        seed_admin(&h.state.pool, "Admin@Example.com").await;
        seed_verified_destination(&h.state.pool, &app.id, "ops@example.com").await;

        // Default setting: enabled, defaults to the linked admin email.
        let (status, body) = send(&h, "GET", &path, Some(&admin), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["enabled"], true, "{body}");
        assert_eq!(body["smtpConfigured"], true);
        assert_eq!(body["usesDefaultRecipients"], true);
        assert_eq!(body["recipients"], json!(["admin@example.com"]));
        assert_eq!(body["defaultRecipients"], json!(["admin@example.com"]));
        assert!(body.get("disabledReason").is_none(), "{body}");

        // Explicit recipients normalize, dedupe and replace the defaults.
        let (status, body) = send(
            &h,
            "PUT",
            &path,
            Some(&admin),
            Some(r#"{"enabled":true,"recipients":["Ops@Example.com","ops@example.com"]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["enabled"], true);
        assert_eq!(body["usesDefaultRecipients"], false);
        assert_eq!(body["recipients"], json!(["ops@example.com"]));
        assert_eq!(body["defaultRecipients"], json!(["admin@example.com"]));

        // Empty list resets to defaults; enabled false persists as disabled.
        let (status, body) = send(
            &h,
            "PUT",
            &path,
            Some(&admin),
            Some(r#"{"enabled":false,"recipients":[]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["enabled"], false);
        assert_eq!(body["usesDefaultRecipients"], true);
        assert_eq!(body["recipients"], json!(["admin@example.com"]));
        let (status, body) = send(&h, "GET", &path, Some(&admin), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["enabled"], false);
        assert_eq!(body["recipients"], json!(["admin@example.com"]));
        h.finish().await;
    }
}
