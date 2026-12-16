//! Router for the `id.<base>` identity host plus the admin API router merged
//! inside the runner's scoped-grant surface.

use axum::{
    extract::{Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Router,
};

use crate::AppState;

use super::pages;

/// Whether `raw` (a Host header or URL host) names this instance's identity
/// host (`id.<base>` under any configured tenant base).
pub fn is_identity_host(state: &AppState, raw: &str) -> bool {
    let host = super::normalize_binding_host(raw);
    state.config.identity_hosts().iter().any(|h| h == &host)
}

async fn require_identity_host(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !is_identity_host(&state, host) {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    next.run(req).await
}

fn is_operator_path(path: &str) -> bool {
    path.starts_with("/api/")
        || path == "/api"
        || path == "/oauth"
        || path.starts_with("/oauth/")
        || path == "/auth"
        || path.starts_with("/auth/")
        || path == "/.well-known/oauth-authorization-server"
        || path == "/.well-known/oauth-protected-resource"
}

/// Operator routes (`/api/v1`, `/oauth`, `/auth`, operator well-knowns) answer
/// only on `api.<base>`. A request with no Host/authority (in-process tests or
/// HTTP/1.0 tooling) is left to the existing auth gates; any present host
/// must be one of the configured API hosts, so `id.<base>` and tenant hosts
/// can never reach them.
pub async fn guard_operator_host(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if !is_operator_path(req.uri().path()) {
        return next.run(req).await;
    }
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri().host().map(str::to_string));
    let Some(host) = host.filter(|h| !h.is_empty()) else {
        return next.run(req).await;
    };
    let host = super::normalize_binding_host(&host);
    if state
        .config
        .api_hosts()
        .iter()
        .any(|allowed| allowed == &host)
    {
        return next.run(req).await;
    }
    (StatusCode::NOT_FOUND, "not found").into_response()
}

/// Public identity-host routes. Mounted outside the runner bearer/grant
/// middlewares (browsers navigate here with only their host cookie); every
/// response carries the host guard so an arbitrary Host header on the API
/// origin cannot reach the IdP pages.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .merge(super::oidc::oidc_router(state))
        .route("/", get(pages::home))
        .route("/signin", get(pages::signin))
        .route("/signup", get(pages::signup))
        .route("/invite", get(pages::signup))
        .route("/account", get(pages::account))
        .route("/logout", get(pages::logout_get))
        .route("/identity/config", get(pages::config_info))
        .route("/identity/login/options", post(pages::login_options))
        .route("/identity/login/complete", post(pages::login_complete))
        .route("/identity/register/options", post(pages::register_options))
        .route(
            "/identity/register/complete",
            post(pages::register_complete),
        )
        .route("/identity/email/request", post(pages::email_request))
        .route("/identity/email/complete", post(pages::email_complete))
        .route("/identity/email/verify", post(pages::email_verify))
        .route("/identity/me", get(pages::me))
        .route("/identity/passkeys", get(pages::list_own_passkeys))
        .route("/identity/passkeys/options", post(pages::passkeys_options))
        .route(
            "/identity/passkeys/complete",
            post(pages::passkeys_complete),
        )
        .route("/identity/passkeys/{id}", delete(pages::delete_own_passkey))
        .route("/identity/logout", post(pages::logout_post))
        .route(
            "/identity/apps/{id}/disconnect",
            post(pages::disconnect_app),
        )
        .route(
            "/identity/projects/{id}/disconnect",
            post(pages::disconnect_project),
        )
        .route("/edge/authorize", get(pages::edge_authorize))
        .route("/edge/consent", post(pages::edge_consent))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_identity_host,
        ))
}
