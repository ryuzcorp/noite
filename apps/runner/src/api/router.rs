//! The runner's REST route table and its two ambient middlewares: bearer auth
//! (`auth::require_bearer`) and the dirty-state marker (`state_sync.mark_dirty`
//! on a successful mutating `/v1/` call). Boot hands the built router to
//! `axum::serve`.

use axum::{
    extract::DefaultBodyLimit,
    middleware,
    routing::{delete, get, post},
    Router,
};
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

use crate::api;
use crate::auth;
use crate::host;
use crate::AppState;

/// Test constructor: an empty webhook secret (fail-closed) and a parked
/// waker — the durable pending set stays the signal, as in production.
#[cfg(test)]
pub fn router_for_tests(state: AppState) -> Router {
    let (reconcile_waker, _reconcile_rx) = api::github_webhook::ReconcileWaker::new();
    let webhook_secret = api::github_webhook::WebhookSecret::new(Vec::new());
    router_with_github(state, webhook_secret, reconcile_waker)
}

/// Boot's router: the sealed GitHub App config supplies the webhook HMAC
/// secret and the reconciler loop shares this waker, so accepted deliveries
/// wake a drain instead of waiting for the next poll.
pub fn router_with_github(
    state: AppState,
    webhook_secret: api::github_webhook::WebhookSecret,
    reconcile_waker: api::github_webhook::ReconcileWaker,
) -> Router {
    Router::new()
        .route("/health", get(api::health))
        .route("/ready", get(api::ready))
        .route("/v1/admin/snapshot", post(api::snapshot))
        .route("/v1/edge/fallback", get(host::edge::edge_fallback))
        .route("/v1/edge/tls-ask", get(host::edge::tls_ask))
        .route("/v1/edge/wake", get(host::edge::wake))
        .route("/v1/edge/env-gate", get(host::env_gate::env_gate))
        .route("/v1/edge/env-auth", get(host::env_gate::env_auth))
        .route("/v1/edge/void-access", get(api::void_access::void_access))
        .route(
            "/v1/edge/asset-fallback",
            get(api::void_platform::asset_fallback::handler),
        )
        .route(
            "/v1/edge/beacon",
            // 16 KiB at the route layer: the `Bytes` extractor can never
            // buffer past the beacon cap (413), whatever the peer sent.
            post(api::edge_beacon::beacon).layer(DefaultBodyLimit::max(
                crate::service::browser_telemetry::BEACON_MAX_BYTES,
            )),
        )
        .route("/v1/admin/stats", get(api::stats))
        .route(
            "/v1/admin/telemetry",
            get(api::get_telemetry).put(api::set_telemetry),
        )
        .route(
            "/v1/admin/update",
            get(api::get_update_status).put(api::set_update_status),
        )
        .route("/v1/apps", get(api::list_apps).post(api::create_app))
        // A slug lookup, static before the `{id}` route below (matchit
        // prefers the literal segment and the shapes differ anyway).
        .route("/v1/apps/by-slug/{slug}", get(api::get_app_by_slug))
        .route(
            "/v1/apps/{id}",
            get(api::get_app)
                .patch(api::patch_app)
                .delete(api::delete_app),
        )
        .route("/v1/apps/{id}/rename", post(api::rename_app))
        .route("/v1/apps/{id}/retry-import", post(api::retry_import))
        .route("/v1/apps/{id}/github-sync", get(api::github_sync_status))
        .route(
            "/v1/apps/{id}/sync-from-github",
            post(api::sync_from_github),
        )
        .route("/v1/apps/{id}/sleep", post(api::sleep_app))
        .route("/v1/apps/{id}/state/stream", get(api::app_state_stream))
        .route(
            "/v1/apps/{id}/domains",
            get(api::list_domains).post(api::add_domain),
        )
        .route("/v1/apps/{id}/domains/verify", post(api::verify_domain))
        .route(
            "/v1/apps/{id}/domains/{hostname}",
            delete(api::remove_domain),
        )
        .route("/v1/apps/{id}/deploys", get(api::list_deploys))
        .route(
            "/v1/apps/{id}/deploys/{deploy_id}/log",
            get(api::deploy_log),
        )
        .route(
            "/v1/apps/{id}/deploys/{deploy_id}/cancel",
            post(api::cancel_deploy),
        )
        .route("/v1/apps/{id}/rollback", post(api::rollback))
        .route("/v1/apps/{id}/deploy", post(api::deploy_branch))
        .route(
            "/v1/apps/{id}/deploys/stream",
            get(api::list_deploys_stream),
        )
        .route("/v1/apps/{id}/git-remote", post(api::git_remote))
        .route("/v1/apps/{id}/tree", get(api::source_tree))
        .route("/v1/apps/{id}/blob/{*path}", get(api::source_blob))
        // Forge routes, under `/git/` so a branch ref and
        // a Git object are never confused with an app route.
        .route("/v1/apps/{id}/git/refs", get(api::git_refs))
        .route("/v1/apps/{id}/git/log", get(api::git_log))
        .route("/v1/apps/{id}/git/commits/{sha}", get(api::git_commit))
        .route("/v1/apps/{id}/git/compare", get(api::git_compare))
        .route("/v1/apps/{id}/git/branches", post(api::git_branch_create))
        .route(
            "/v1/apps/{id}/git/branches/{*name}",
            delete(api::git_branch_delete),
        )
        .route("/v1/apps/{id}/metrics", get(api::app_metrics))
        .route("/v1/apps/{id}/metrics/breakdown", get(api::app_breakdown))
        .route(
            "/v1/apps/{id}/metrics/version",
            get(api::app_metrics_version),
        )
        .route("/v1/apps/{id}/errors", get(api::list_errors))
        .route("/v1/apps/{id}/errors/ingest-key", get(api::get_ingest_key))
        .route(
            "/v1/apps/{id}/errors/ingest-key/rotate",
            post(api::rotate_ingest_key),
        )
        .route(
            "/v1/apps/{id}/errors/{fingerprint}",
            get(api::get_error).patch(api::set_error_status),
        )
        .route("/v1/apps/{id}/errors/stream", get(api::list_errors_stream))
        .route(
            "/v1/apps/{id}/limits",
            get(api::get_limits).put(api::set_limits),
        )
        // Envelope ingest is project-addressed (the key carries the app), so
        // it is not under an app id.
        .route("/v1/errors/ingest", post(api::ingest_errors))
        .route(
            "/v1/apps/{id}/events",
            get(api::list_events).post(api::log_event),
        )
        .route("/v1/apps/{id}/events/stream", get(api::list_events_stream))
        .route("/v1/apps/{id}/events/channels", get(api::list_channels))
        .route("/v1/apps/{id}/identify", post(api::identify_user))
        .route(
            "/v1/apps/{id}/users/{user_id}/props",
            get(api::get_user_props),
        )
        .route(
            "/v1/apps/{id}/insights",
            get(api::list_insights).post(api::set_insight),
        )
        .route("/v1/apps/{id}/logs", get(api::app_logs))
        .route("/v1/apps/{id}/logs/stream", get(api::app_logs_stream))
        .route("/v1/apps/{id}/storage", get(api::app_storage))
        .route(
            "/v1/apps/{id}/storage/d1/{database_id}/tables",
            get(api::app_d1_tables),
        )
        .route(
            "/v1/apps/{id}/storage/d1/{database_id}/tables/{table}/schema",
            get(api::app_d1_schema),
        )
        .route(
            "/v1/apps/{id}/storage/d1/{database_id}/tables/{table}/rows",
            post(api::app_d1_rows),
        )
        .route(
            "/v1/apps/{id}/storage/d1/{database_id}/write",
            post(api::app_d1_write),
        )
        .route(
            "/v1/apps/{id}/storage/d1/{database_id}/delete-rows",
            post(api::app_d1_delete_rows),
        )
        .route(
            "/v1/apps/{id}/source/commit",
            post(api::app_source_commit).layer(DefaultBodyLimit::max(
                crate::host::web_commit::MAX_COMMIT_BODY_BYTES,
            )),
        )
        .route("/v1/apps/{id}/storage/do/{class_name}", get(api::app_do))
        .route("/v1/apps/{id}/storage/r2/{bucket}", get(api::app_r2))
        .route(
            "/v1/apps/{id}/storage/r2/{bucket}/object",
            get(api::app_r2_object)
                .put(api::app_r2_put)
                .delete(api::app_r2_delete),
        )
        .route(
            "/v1/apps/{id}/storage/r2/{bucket}/raw",
            get(api::app_r2_raw),
        )
        .route(
            "/v1/apps/{id}/storage/r2/{bucket}/delete",
            post(api::app_r2_delete_many),
        )
        .route(
            "/v1/apps/{id}/environments",
            get(api::list_environments).post(api::create_environment),
        )
        .route(
            "/v1/apps/{id}/environments/{env_id}",
            axum::routing::patch(api::update_environment).delete(api::delete_environment),
        )
        .route(
            "/v1/apps/{id}/environments/{env_id}/deploy",
            post(api::deploy_environment),
        )
        .route(
            "/v1/apps/{id}/environments/{env_id}/env",
            get(api::list_environment_env).post(api::set_environment_env),
        )
        .route(
            "/v1/apps/{id}/environments/{env_id}/env/{name}",
            delete(api::delete_environment_env),
        )
        .route(
            "/v1/apps/{id}/environments/{env_id}/grant",
            post(api::grant_environment),
        )
        .route("/v1/apps/{id}/env", get(api::list_env).post(api::set_env))
        .route("/v1/apps/{id}/env/{name}", delete(api::delete_env))
        .route(
            "/v1/preview-host-shadowed",
            get(host::preview_auth::preview_host_shadowed),
        )
        .route("/v1/git/{slug}/info/refs", get(host::git_http::info_refs))
        .route(
            "/v1/git/{slug}/git-upload-pack",
            post(host::git_http::upload_pack),
        )
        .route(
            "/v1/git/{slug}/git-receive-pack",
            post(host::git_http::receive_pack).layer(DefaultBodyLimit::disable()),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            |axum::extract::State(s): axum::extract::State<AppState>, req, next| async move {
                auth::require_bearer(s, req, next).await
            },
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            |axum::extract::State(s): axum::extract::State<AppState>,
             req: axum::http::Request<axum::body::Body>,
             next: axum::middleware::Next| async move {
                let dirty = matches!(
                    req.method(),
                    &axum::http::Method::POST
                        | &axum::http::Method::PATCH
                        | &axum::http::Method::PUT
                        | &axum::http::Method::DELETE
                ) && req.uri().path().starts_with("/v1/");
                let resp = next.run(req).await;
                if dirty && resp.status().is_success() {
                    s.state_sync.mark_dirty();
                }
                resp
            },
        ))
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
        .merge(api::farol::router(
            &state,
            state.config.dashboard_origins.clone(),
        ))
        // The large-body v2 commits route carries its own middleware stack
        // (scoped grant, response policy, dashboard CORS + origin check)
        // with a 25 MiB-decoded body budget instead of the `/api/v1` 64 KiB one.
        .merge(api::farol_commits::commit_router(&state))
        .merge(api::farol_ingest::router().layer(CorsLayer::permissive()))
        // Stock-`void`-CLI compatibility (stack spec §13, spike): Void platform
        // paths live where the CLI expects them, outside the v1 bearer and
        // the v2 grant middleware — the module enforces runner grants itself.
        .merge(api::void_platform::public_router())
        .merge(api::void_platform::router(&state))
        // Signed GitHub deliveries (own HMAC auth) and the public preview-auth
        // browser flow (passkey session + one-time codes): both mount outside
        // the v1 bearer middleware, same posture as the ingest routes.
        .merge(
            api::github_webhook::router(webhook_secret, reconcile_waker).route_layer(
                middleware::from_fn_with_state(state.clone(), api::farol_hosted::refuse_hosted),
            ),
        )
        .merge(crate::host::preview_auth::router(&state))
        // Human authentication (stack spec §4.4): runner-rendered pages plus
        // the passkey ceremony endpoints. Same-origin by construction (the
        // pages and their `fetch` calls share the API origin), so they mount
        // outside the bearer/grant middlewares — the module enforces
        // sessions, tokens, and same-origin. The session routers stay
        // CORS-free on purpose: authorize/consent are top-level navigations
        // (browsers send no `Origin` there, or the API origin itself on
        // form POSTs, which is not a dashboard origin), and an origin
        // allowlist would 403 exactly the navigations it should carry.
        // Stack spec §4.10: operator-only over loopback on hosted installs.
        .merge(
            api::farol_auth::public_router(api::farol_auth::limits_for(&state))
                .layer(DefaultBodyLimit::max(api::farol_auth::AUTH_BODY_MAX))
                .route_layer(middleware::from_fn_with_state(
                    state.clone(),
                    api::farol_hosted::loopback_only,
                )),
        )
        .merge(
            api::farol_auth::session_router(&state, api::farol_auth::limits_for(&state))
                .layer(DefaultBodyLimit::max(api::farol_auth::AUTH_BODY_MAX))
                .route_layer(middleware::from_fn_with_state(
                    state.clone(),
                    api::farol_hosted::loopback_only,
                )),
        )
        // OAuth 2.1 fetch surface (stack spec §4.4): metadata, registration,
        // token, and revocation are `fetch`ed cross-origin by the browser
        // dashboard, so they ride the same dashboard-origins CORS +
        // `check_origin` posture as `/api/v1`. (The invites API already rides
        // it: `authenticated_router` merges inside `farol::router`.) The
        // OAuth session router (authorize/consent navigations) stays
        // unlayered per above. Stack spec §4.10: operator-only over
        // loopback on hosted installs.
        .merge(
            api::farol_oauth::public_oauth_router(state.clone())
                .layer(DefaultBodyLimit::max(api::farol_auth::AUTH_BODY_MAX))
                .layer(api::farol::dashboard_cors(&state.config.dashboard_origins))
                .layer(middleware::from_fn_with_state(
                    state.config.dashboard_origins.clone(),
                    api::farol::check_origin,
                ))
                .route_layer(middleware::from_fn_with_state(
                    state.clone(),
                    api::farol_hosted::loopback_only,
                )),
        )
        .merge(
            api::farol_oauth::oauth_session_router(state.clone())
                .layer(DefaultBodyLimit::max(api::farol_auth::AUTH_BODY_MAX))
                .route_layer(middleware::from_fn_with_state(
                    state.clone(),
                    api::farol_hosted::loopback_only,
                )),
        )
        // Operator surfaces answer only on `api.<base>`; identity surfaces
        // only on `id.<base>`.
        .layer(middleware::from_fn_with_state(
            state.clone(),
            crate::identity::router::guard_operator_host,
        ))
        // Noite ID (`id.<base>`): hosted pages, passkey ceremonies and the
        // OIDC provider. Public navigations; the module's own host guard
        // refuses any request whose Host is not the configured identity host.
        .merge(crate::identity::router::router(&state))
        .with_state(state)
}
