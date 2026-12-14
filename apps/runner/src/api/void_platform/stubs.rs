//! Refusal stubs for stock-`void`-CLI surfaces Noite never serves.
//!
//! Every handler here answers the route the CLI actually calls with a loud
//! refusal — the standard capability sentence where upstream names a
//! capability (`customDomains`, `email`, `githubActions`), a plain sentence
//! where no capability name exists (team membership, zero-trust,
//! `database-url`, `auth/link`). A raw axum 404 would surface as an
//! unparsed CLI error; these stubs print `… (HTTP 501): <message>` instead.
//!
//! Deliberately absent: anything under `/security/*` (the CLI's graceful
//! `tooOld` path depends on the fallback 404 staying bodyless) and the
//! deploy-gate refusals in [`super::manifest`]. Nothing here audits — every
//! refusal is a fixed sentence with no project data — and every
//! project-scoped stub resolves through the shared
//! [`super::projects::app_scoped`] resolver, so a missing project and an
//! unauthorised project both read 403 for non-instance grants (scope
//! before existence, module-wide).

use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

use crate::{
    authority::{Access, Scope},
    AppState,
};

use super::{
    err,
    projects::{app_scoped, app_scoped_any},
};

/// Standard capability sentence: `{error, capability, message}`, the shape
/// upstream `capabilityUnavailable()` and [`super::manifest::Refusal`]
/// both emit. The CLI prints the `message` verbatim.
fn capability(capability: &'static str, message: String) -> Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({
            "error": "platform capability unavailable",
            "capability": capability,
            "message": message,
        })),
    )
        .into_response()
}

/// Plain refusal where no upstream capability name exists. Still 501 so the
/// CLI prints `… (HTTP 501): <message>`; never a fabricated `capability`.
fn plain(message: String) -> Response {
    err(StatusCode::NOT_IMPLEMENTED, "unsupported", message)
}

async fn scoped_read(state: &AppState, access: &Access, id: &str) -> Option<Response> {
    app_scoped(&state.pool, access, Scope::ProjectRead, id)
        .await
        .err()
}

async fn scoped_write(state: &AppState, access: &Access, id: &str) -> Option<Response> {
    app_scoped(&state.pool, access, Scope::ProjectDeploy, id)
        .await
        .err()
}

// --- Custom domains (501 `customDomains` ×4; Cello has no custom domains) ---

pub async fn domains_add_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    capability(
        "customDomains",
        "This Void platform does not support custom domains.".into(),
    )
}

pub async fn domains_list_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_read(&state, &access, &id).await {
        return res;
    }
    capability(
        "customDomains",
        "This Void platform does not support custom domains.".into(),
    )
}

pub async fn domain_status_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, _domain_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(res) = scoped_read(&state, &access, &id).await {
        return res;
    }
    capability(
        "customDomains",
        "This Void platform does not support custom domains.".into(),
    )
}

pub async fn domain_remove_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, _domain_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    capability(
        "customDomains",
        "This Void platform does not support custom domains.".into(),
    )
}

// --- Email (501 `email`; Cello has no Email) ---

const EMAIL_MESSAGE: &str = "This Void platform does not enable email.";

pub async fn email_usage_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_read(&state, &access, &id).await {
        return res;
    }
    capability("email", EMAIL_MESSAGE.into())
}

pub async fn email_logs_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_read(&state, &access, &id).await {
        return res;
    }
    capability("email", EMAIL_MESSAGE.into())
}

pub async fn email_operation_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, _operation_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(res) = scoped_read(&state, &access, &id).await {
        return res;
    }
    capability("email", EMAIL_MESSAGE.into())
}

pub async fn email_destinations_list_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_read(&state, &access, &id).await {
        return res;
    }
    capability("email", EMAIL_MESSAGE.into())
}

pub async fn email_destinations_add_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    capability("email", EMAIL_MESSAGE.into())
}

pub async fn email_destination_remove_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, _destination_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    capability("email", EMAIL_MESSAGE.into())
}

pub async fn email_settings_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_read(&state, &access, &id).await {
        return res;
    }
    capability("email", EMAIL_MESSAGE.into())
}

pub async fn email_alias_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    capability("email", EMAIL_MESSAGE.into())
}

pub async fn email_domains_list_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_read(&state, &access, &id).await {
        return res;
    }
    capability("email", EMAIL_MESSAGE.into())
}

pub async fn email_domains_add_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    capability("email", EMAIL_MESSAGE.into())
}

pub async fn email_domain_get_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, _domain)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(res) = scoped_read(&state, &access, &id).await {
        return res;
    }
    capability("email", EMAIL_MESSAGE.into())
}

pub async fn email_domain_remove_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, _domain)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    capability("email", EMAIL_MESSAGE.into())
}

pub async fn email_domain_rotate_secret_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, _domain)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    capability("email", EMAIL_MESSAGE.into())
}

pub async fn email_domain_sync_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, _domain)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    capability("email", EMAIL_MESSAGE.into())
}

// --- Feature flags (501 `flagship`; Cello has no Flagship binding) ---

pub async fn flags_set_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, _key)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    capability(
        "flagship",
        "This Void platform does not enable feature flags.".into(),
    )
}

// --- GitHub (501 `githubActions`; Noite's own git integration is separate) ---

const GITHUB_MESSAGE: &str =
    "This Void platform does not connect GitHub repositories; use Noite's GitHub integration.";

pub async fn github_project_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    // Connect (POST) needs deploy scope; get/status (GET) reads. The
    // refusal is identical either way, but a read-only grant should still
    // be able to ask `github status` and hear the sentence rather than a
    // 403, so either scope passes — resolved through the shared resolver,
    // so a missing project and an unauthorised project both read 403.
    if let Err(res) = app_scoped_any(
        &state.pool,
        &access,
        &[Scope::ProjectRead, Scope::ProjectDeploy],
        &id,
    )
    .await
    {
        return res;
    }
    capability("githubActions", GITHUB_MESSAGE.into())
}

pub async fn github_account_handler() -> impl IntoResponse {
    capability("githubActions", GITHUB_MESSAGE.into())
}

// --- Team / membership (no capability name; plain sentence) ---

const TEAM_MESSAGE: &str = "Noite does not use team membership; access is granted with scoped project tokens — run `void project token create`.";

pub async fn team_project_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_read(&state, &access, &id).await {
        return res;
    }
    plain(TEAM_MESSAGE.into())
}

pub async fn team_project_member_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, _member)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    plain(TEAM_MESSAGE.into())
}

pub async fn team_project_invitation_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, _invitation)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    plain(TEAM_MESSAGE.into())
}

/// `POST /projects/{id}/invitations`: inviting mutates, so the deploy
/// scope gates it; the list half of the route stays on the read check.
pub async fn team_invitations_add_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    plain(TEAM_MESSAGE.into())
}

pub async fn team_leave_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    plain(TEAM_MESSAGE.into())
}

/// Account-level invitation surfaces carry no project to scope against; the
/// bearer grant itself is the only gate, enforced by `grant_middleware`.
pub async fn team_account_handler() -> impl IntoResponse {
    plain(TEAM_MESSAGE.into())
}

// --- Zero Trust (no capability name; plain sentence) ---

const ZERO_TRUST_MESSAGE: &str =
    "Noite does not implement Cloudflare Zero Trust protection on Void projects.";

pub async fn zero_trust_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_read(&state, &access, &id).await {
        return res;
    }
    plain(ZERO_TRUST_MESSAGE.into())
}

pub async fn zero_trust_reconcile_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    plain(ZERO_TRUST_MESSAGE.into())
}

/// `PUT /projects/{id}/zero-trust`: replacing policy mutates, so the
/// deploy scope gates it; status stays on the read check.
pub async fn zero_trust_put_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    plain(ZERO_TRUST_MESSAGE.into())
}

/// `POST /projects/{id}/zero-trust/public-request/bypass`: a public
/// security-scan bypass request; there is no scanner plane, so answer the
/// same loud plain refusal as the rest of Zero Trust.
pub async fn zero_trust_bypass_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    plain(ZERO_TRUST_MESSAGE.into())
}

// --- External database URL (Hyperdrive-only; match the `/database` refusal) ---

const DATABASE_URL_MESSAGE: &str =
    "This Void platform does not provision external databases; use D1.";

pub async fn database_url_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_read(&state, &access, &id).await {
        return res;
    }
    plain(DATABASE_URL_MESSAGE.into())
}

/// `PUT /projects/{id}/database-url`: pointing at an external database
/// mutates, so the deploy scope gates it; the read half stays on read.
pub async fn database_url_put_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(res) = scoped_write(&state, &access, &id).await {
        return res;
    }
    plain(DATABASE_URL_MESSAGE.into())
}

// --- Account link (single login method; the CLI posts `{connectionId}`) ---

pub async fn auth_link_handler() -> impl IntoResponse {
    plain("Noite has a single login method; linking another login is not supported.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn body_text(response: Response) -> (StatusCode, serde_json::Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("stub body reads");
        let value: serde_json::Value = serde_json::from_slice(&bytes).expect("stub body is JSON");
        (status, value)
    }

    #[tokio::test]
    async fn capability_stub_shape_matches_refusal_contract() {
        let (status, value) = body_text(capability("customDomains", "nope.".into())).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(
            value.get("error").and_then(|v| v.as_str()),
            Some("platform capability unavailable")
        );
        assert_eq!(
            value.get("capability").and_then(|v| v.as_str()),
            Some("customDomains")
        );
        assert_eq!(value.get("message").and_then(|v| v.as_str()), Some("nope."));
    }

    #[tokio::test]
    async fn plain_stub_carries_no_capability() {
        let (status, value) = body_text(plain(TEAM_MESSAGE.into())).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert!(value.get("capability").is_none());
        let message = value.get("message").and_then(|v| v.as_str()).unwrap_or("");
        assert!(message.contains("project token"), "{message}");
    }

    #[tokio::test]
    async fn account_stubs_refuse_loudly() {
        for response in [
            github_account_handler().await.into_response(),
            team_account_handler().await.into_response(),
            auth_link_handler().await.into_response(),
        ] {
            let (status, value) = body_text(response).await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
            assert!(value.get("message").and_then(|v| v.as_str()).is_some());
        }
    }
}
