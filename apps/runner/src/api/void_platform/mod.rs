//! Stock-`void`-CLI compatibility (stack spec §13, spike).
//!
//! The runner serves the open Void platform contract so the stock `void` CLI
//! can `void connect <runner>` and `void deploy --platform void`. A Void
//! project is a Noite app (slug 1:1); an uploaded deploy becomes a normal
//! target deployment with the `upload` intent and activates through the
//! stock pipeline (D1 migrations included).
//!
//! Route placement is deliberate: these paths live where the CLI expects
//! them (`/.well-known/void-platform`, `/auth/*`, `/projects/*`,
//! `/void-upload/*`), never under `/api/v1`. The two routers mount in
//! [`crate::api::router`] outside the v1 bearer middleware:
//! [`public_router`] carries no credential (discovery, the browser login
//! page, single-use codes/tokens), [`router`] enforces runner grants (the
//! same [`crate::authority`] policy as the runner API, no second identity
//! store).
//!
//! Blunt edges of the spike (see the §13 gap list): edge rule translation
//! (redirect/header/ISR), remote bindings, custom domains, sandboxes, and
//! in-flight cancel all refuse loudly or stay unwired; the deploy log says
//! which.

pub(crate) mod ai;
pub(crate) mod analytics;
pub(crate) mod asset_fallback;
pub(crate) mod auth;
mod builds;
pub(crate) mod cas_gc;
mod deploy;
pub(crate) mod discovery;
mod domains;
pub(crate) mod drive;
mod edge_wrap;
pub(crate) mod email;
mod events;
mod logs;
mod manifest;
pub(crate) use manifest::{is_application_binding_name, is_send_email_binding_name};
pub(crate) mod operator_core;
mod operator_extras;
pub(crate) mod ops;
mod project_admin;
pub(crate) mod projects;
pub(crate) mod remotedb;
pub(crate) mod requests;
mod revalidate;
#[cfg(test)]
mod route_tests;
pub(crate) mod schema;
mod secrets;
mod stubs;
mod zero_trust;
use axum::{
    extract::DefaultBodyLimit,
    routing::{delete, get, patch, post, put},
    Router,
};

use crate::AppState;

/// Lowercase hex of a digest. The pinned `generic-array` does not implement
/// `LowerHex`, so every digest in this module encodes by hand.
pub(super) fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Public surface: discovery, browser login, code exchange, upload PUTs.
/// No credential by design; every mutating step spends a single-use secret.
pub fn public_router() -> Router<AppState> {
    Router::new()
        .route(
            "/.well-known/void-platform",
            get(discovery::discovery_handler),
        )
        .route("/capabilities", get(discovery::capabilities_handler))
        .route("/auth/login", get(auth::login_page_handler))
        .route("/auth/login/decision", post(auth::login_decision_handler))
        .route("/auth/cli/status", get(auth::login_status_handler))
        .route("/auth/cli/approve", post(auth::login_approve_handler))
        .route("/auth/cli/token", post(auth::login_token_handler))
        .route("/void-upload/asset/{token}", put(deploy::put_asset_handler))
        .route(
            "/email/verify",
            get(email::verify_email_page_handler).post(email::verify_email_post_handler),
        )
        .route(
            "/email/verify/{token}",
            get(email::verify_email_link_page_handler),
        )
        .route(
            "/void-proxy/email/send",
            post(email::proxy_send_handler).layer(DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route(
            "/void-upload/worker/{token}",
            put(deploy::put_worker_handler),
        )
        // Uploaded bytes are small individually but numerous; the per-route
        // cap stays generous while the handler enforces declared sizes.
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
}

/// Granted surface: every handler takes `Extension<Access>` from
/// [`grant_middleware`] and checks its scope against the project.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/ai/run", post(ai::run_handler))
        .route("/ai/models", post(ai::models_handler))
        .route("/ai/toMarkdown", post(ai::to_markdown_handler))
        .route("/ai/provider", post(ai::provider_handler))
        .route("/me", get(auth::whoami_handler))
        .route(
            "/projects",
            get(projects::list_handler).post(projects::create_handler),
        )
        .route("/projects/choices", get(projects::choices_handler))
        .route("/projects/resolve", get(projects::resolve_handler))
        .route(
            "/projects/{id}",
            get(projects::get_handler).delete(projects::delete_handler),
        )
        .route(
            "/projects/{id}/deployments",
            get(ops::list_deployments_handler),
        )
        .route(
            "/projects/{id}/deployments/{deployment_id}/events",
            get(events::poll_handler),
        )
        .route(
            "/projects/{id}/deployments/{deployment_id}/cancel",
            post(ops::cancel_handler),
        )
        .route(
            "/projects/{id}/deploy/preflight",
            post(deploy::preflight_handler),
        )
        .route(
            "/projects/{id}/deploy/upload-urls",
            post(deploy::upload_urls_handler),
        )
        .route(
            "/projects/{id}/deploy/worker-upload-urls",
            post(deploy::worker_upload_urls_handler),
        )
        .route("/projects/{id}/deploy", post(deploy::deploy_handler))
        .route("/projects/{id}/rollback", post(ops::rollback_handler))
        .route(
            "/projects/{id}/revalidate",
            post(revalidate::revalidate_handler),
        )
        .route("/projects/{id}/builds", get(builds::list_handler))
        .route(
            "/projects/{id}/builds/{build_id}/logs",
            get(builds::logs_handler),
        )
        .route("/projects/{id}/logs", get(logs::logs_handler))
        .route(
            "/projects/{id}/analytics",
            get(analytics::analytics_handler),
        )
        .route(
            "/projects/{id}/analytics/breakdown",
            get(analytics::breakdown_handler),
        )
        .route(
            "/projects/{id}/analytics/settings",
            put(analytics::settings_handler),
        )
        .route("/projects/{id}/migrations", get(remotedb::status_handler))
        .route(
            "/projects/{id}/migrations/apply",
            post(remotedb::apply_handler),
        )
        .route(
            "/projects/{id}/migrations/rename",
            post(remotedb::rename_handler),
        )
        .route("/projects/{id}/requests", get(requests::requests_handler))
        .route("/d1/query", post(remotedb::d1_query_proxy_handler))
        .route("/projects/{id}/secrets", get(secrets::list_handler))
        .route(
            "/projects/{id}/secrets/{name}",
            put(secrets::put_handler).delete(secrets::delete_handler),
        )
        .route("/projects/{id}/resources", get(projects::resources_handler))
        .route(
            "/projects/{id}/tokens",
            get(auth::list_tokens_handler).post(auth::create_token_handler),
        )
        .route(
            "/projects/{id}/tokens/{credential_id}",
            delete(auth::revoke_token_handler),
        )
        .route(
            "/projects/{id}/tokens/{credential_id}/renew",
            post(auth::renew_token_handler),
        )
        .route(
            "/projects/{id}/prerender-token",
            post(ops::prerender_token_handler),
        )
        .route(
            "/projects/{id}/database",
            post(ops::provision_database_handler),
        )
        .route(
            "/projects/{id}/domains",
            get(domains::list_handler).post(domains::add_handler),
        )
        .route(
            "/projects/{id}/domains/{domain_id}",
            get(domains::status_handler).delete(domains::remove_handler),
        )
        .route(
            "/projects/{id}/flags/{key}",
            put(project_admin::set_flag_handler),
        )
        .route("/projects/{id}/email/usage", get(email::usage_handler))
        .route("/projects/{id}/email/logs", get(email::logs_handler))
        .route(
            "/projects/{id}/email/operations/{operation_id}",
            get(email::operation_handler),
        )
        .route(
            "/projects/{id}/email/destinations",
            get(email::destinations_list_handler).post(email::destinations_add_handler),
        )
        .route(
            "/projects/{id}/email/destinations/{destination_id}",
            delete(email::destination_remove_handler),
        )
        .route(
            "/projects/{id}/email/settings",
            get(email::settings_handler),
        )
        .route("/projects/{id}/email/alias", put(email::alias_handler))
        .route(
            "/projects/{id}/email/domains",
            get(email::domains_list_handler).post(email::domains_add_handler),
        )
        .route(
            "/projects/{id}/email/domains/{domain}",
            get(email::domain_get_handler).delete(email::domain_remove_handler),
        )
        .route(
            "/projects/{id}/email/domains/{domain}/rotate-secret",
            post(email::domain_rotate_secret_handler),
        )
        .route(
            "/projects/{id}/email/domains/{domain}/sync",
            post(email::domain_sync_handler),
        )
        .route(
            "/projects/{id}/github",
            get(stubs::github_project_handler)
                .post(stubs::github_project_handler)
                .patch(stubs::github_project_handler)
                .delete(stubs::github_project_handler),
        )
        .route("/github/install-url", get(stubs::github_account_handler))
        .route("/github/installations", get(stubs::github_account_handler))
        .route(
            "/github/connect-authorize-url",
            get(stubs::github_account_handler),
        )
        .route("/github/link-url", get(stubs::github_account_handler))
        .route("/github/link/complete", post(stubs::github_account_handler))
        .route("/github/join-url", get(stubs::github_account_handler))
        .route("/github/join/complete", post(stubs::github_account_handler))
        .route("/projects/{id}/members", get(stubs::team_project_handler))
        .route(
            "/projects/{id}/members/{member_id}",
            patch(stubs::team_project_member_handler).delete(stubs::team_project_member_handler),
        )
        .route(
            "/projects/{id}/invitations",
            get(stubs::team_project_handler).post(stubs::team_invitations_add_handler),
        )
        .route(
            "/projects/{id}/invitations/{invitation_id}",
            delete(stubs::team_project_invitation_handler),
        )
        .route("/projects/{id}/leave", post(stubs::team_leave_handler))
        .route("/me/project-invitations", get(stubs::team_account_handler))
        .route(
            "/project-invitations/{invitation_id}/accept",
            post(stubs::team_account_handler),
        )
        .route(
            "/project-invitations/{invitation_id}/decline",
            post(stubs::team_account_handler),
        )
        .route(
            "/projects/{id}/zero-trust",
            get(zero_trust::project_status_handler).put(zero_trust::project_put_handler),
        )
        .route(
            "/projects/{id}/zero-trust/reconcile",
            post(zero_trust::project_reconcile_handler),
        )
        .route(
            "/projects/{id}/zero-trust/public-request/bypass",
            post(zero_trust::project_bypass_handler),
        )
        .route(
            "/projects/{id}/database-url",
            get(stubs::database_url_handler).put(stubs::database_url_put_handler),
        )
        .route("/auth/link", post(stubs::auth_link_handler))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            grant_middleware,
        ))
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024))
        .merge(operator_core::router_with_extras(
            state,
            operator_extras::router(),
        ))
}

async fn grant_middleware(
    axum::extract::State(state): axum::extract::State<AppState>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::{header, StatusCode};
    let token = req
        .headers()
        .get_all(header::AUTHORIZATION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|v| v.strip_prefix("Bearer ").map(str::to_string));
    let Some(token) = token else {
        return err(
            StatusCode::UNAUTHORIZED,
            "missing token",
            "bearer token required".into(),
        );
    };
    match crate::authority::authenticate(&state.pool, &token).await {
        Ok(Some(access)) => {
            req.extensions_mut().insert(access);
            next.run(req).await
        }
        // The stock CLI decides "re-login" vs "fatal" on this exact code
        // (`isExpiredTokenError` needs status 401 + `error:
        // "invalid or expired token"` parsed from a JSON body): a dead
        // stored credential must read as expired so `void connect` starts
        // a fresh browser login instead of aborting. Plaintext here made
        // every stale keyring token a fatal connect failure.
        Ok(None) => err(
            StatusCode::UNAUTHORIZED,
            "invalid or expired token",
            "unknown or revoked token".into(),
        ),
        Err(failure) => {
            tracing::error!(error = %failure, "void grant lookup failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            )
        }
    }
}

/// `{ error, message }` — the shape the CLI's error formatter reads.
pub fn err(
    status: axum::http::StatusCode,
    error: &str,
    message: String,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        status,
        axum::Json(serde_json::json!({ "error": error, "message": message })),
    )
        .into_response()
}
