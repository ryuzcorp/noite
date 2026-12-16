//! Router for the `id.<base>` identity host plus the admin API router merged
//! inside the runner's scoped-grant surface.

use axum::{
    extract::{Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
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

/// Public identity-host routes. Mounted outside the runner bearer/grant
/// middlewares (browsers navigate here with only their host cookie); every
/// response carries the host guard so an arbitrary Host header on the API
/// origin cannot reach the IdP pages.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/edge/authorize", get(pages::edge_authorize))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_identity_host,
        ))
}
