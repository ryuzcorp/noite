//! Public control-plane boundary. Runner grants never pass through the
//! previous control worker, and the runner master key is not a bearer token.
use std::sync::Arc;

use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Serialize;
use tower_http::cors::{AllowOrigin, CorsLayer};
use utoipa::{
    openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme},
    OpenApi, ToSchema,
};

use crate::{authority, AppState};

use super::{
    farol_alerts, farol_audit, farol_builds, farol_commits, farol_console, farol_data, farol_fence,
    farol_grants, farol_hosted, farol_kv, farol_mcp, farol_observe, farol_ops, farol_pairing,
    farol_previews, farol_projects, farol_replay, farol_sandbox, farol_snapshots, farol_streams,
    farol_transfer, farol_usage, farol_workflows,
};

#[derive(Serialize, ToSchema)]
struct ErrorBody {
    code: &'static str,
    message: &'static str,
}

fn error(status: StatusCode, code: &'static str, message: &'static str) -> Response {
    (status, Json(ErrorBody { code, message })).into_response()
}

fn unauthorized() -> Response {
    let mut res = error(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "Valid runner grant required",
    );
    res.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Bearer realm=\"noite\""),
    );
    res
}

/// The MCP challenge (RFC 9728 §5.1): MCP clients discover the
/// authorization server from the 401 itself instead of guessing metadata
/// URLs. Every other API route keeps the plain `realm` challenge so the
/// installed CLI contract does not move.
fn mcp_unauthorized(state: &AppState) -> Response {
    let mut res = error(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "Valid runner grant required",
    );
    let challenge = format!(
        "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
        state.config.public_api_origin()
    );
    res.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_str(&challenge).unwrap_or(HeaderValue::from_static("Bearer")),
    );
    res
}

pub(super) fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    let (scheme, token) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

pub(crate) trait FarolRouteExt {
    /// Mount a Farol route at canonical `/api/v1{path}`.
    fn farol_route(self, path: &str, method_router: axum::routing::MethodRouter<AppState>) -> Self;
}

impl FarolRouteExt for Router<AppState> {
    fn farol_route(self, path: &str, method_router: axum::routing::MethodRouter<AppState>) -> Self {
        debug_assert!(path.starts_with('/'));
        self.route(&format!("/api/v1{path}"), method_router)
    }
}

pub(crate) async fn grant(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    // MCP clients learn the authorization server from the challenge.
    let mcp = req.uri().path() == "/api/v1/mcp";
    let Some(token) = bearer(req.headers()) else {
        return if mcp {
            mcp_unauthorized(&state)
        } else {
            unauthorized()
        };
    };
    match authority::authenticate(&state.pool, token).await {
        Ok(Some(access)) => {
            req.extensions_mut().insert(access);
            next.run(req).await
        }
        Ok(None) => {
            if mcp {
                mcp_unauthorized(&state)
            } else {
                unauthorized()
            }
        }
        Err(err) => {
            tracing::error!(error = %err, "runner grant lookup failed");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Runner authority unavailable",
            )
        }
    }
}

// Translate legacy service/extractor errors at the transport edge. Do not
// return arbitrary SQL, object-store, build, or filesystem error chains.
pub(crate) async fn response_policy(req: Request, next: Next) -> Response {
    // Client-wait budgets longer than the 15 s default for the data routes
    // whose backends legitimately run longer (streaming R2 bodies, D1/R2
    // mutations). The budget bounds the client's wait; spawned mutation
    // tasks always run to completion and audit.
    let budget = farol_data::route_budget(req.method(), req.uri().path());
    let mut res = match tokio::time::timeout(budget, next.run(req)).await {
        Ok(res) if !res.status().is_client_error() && !res.status().is_server_error() => res,
        Ok(res)
            if res
                .headers()
                .get(header::CONTENT_TYPE)
                .is_some_and(|v| v == "application/json") =>
        {
            res
        }
        Ok(res) => {
            let status = res.status();
            let (code, message) = match status {
                StatusCode::NOT_FOUND => ("not_found", "Resource not found"),
                StatusCode::FORBIDDEN => ("forbidden", "Grant does not allow this operation"),
                StatusCode::CONFLICT => ("conflict", "Operation conflicts with current state"),
                StatusCode::METHOD_NOT_ALLOWED => ("method_not_allowed", "Method not allowed"),
                StatusCode::PAYLOAD_TOO_LARGE => ("body_too_large", "Request body exceeds limit"),
                StatusCode::UNSUPPORTED_MEDIA_TYPE => {
                    ("unsupported_media_type", "Content type is not supported")
                }
                status if status.is_client_error() => ("invalid_request", "Invalid request"),
                _ => ("runner_error", "Runner could not complete the request"),
            };
            let mut mapped = error(status, code, message);
            if let Some(allow) = res.headers().get(header::ALLOW) {
                mapped.headers_mut().insert(header::ALLOW, allow.clone());
            }
            mapped
        }
        Err(_) => error(
            StatusCode::GATEWAY_TIMEOUT,
            "deadline_exceeded",
            "Request deadline exceeded",
        ),
    };
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

#[derive(Clone, Debug)]
pub(crate) struct DashboardOrigins(Arc<[HeaderValue]>);

impl Default for DashboardOrigins {
    fn default() -> Self {
        Self(Arc::new([HeaderValue::from_static(
            "https://app.noite.now",
        )]))
    }
}

impl DashboardOrigins {
    pub(crate) fn parse(extra: Option<&str>) -> anyhow::Result<Self> {
        let mut allowed = vec![HeaderValue::from_static("https://app.noite.now")];
        for origin in extra
            .into_iter()
            .flat_map(|list| list.split(','))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let url = reqwest::Url::parse(origin)?;
            anyhow::ensure!(
                (url.scheme() == "https"
                    || (url.scheme() == "http"
                        && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))))
                    && url.origin().ascii_serialization() == origin,
                "dashboard origins must be canonical HTTPS origins or HTTP loopback origins"
            );
            allowed.push(HeaderValue::from_str(origin)?);
        }
        Ok(Self(allowed.into()))
    }

    fn includes(&self, origin: &HeaderValue) -> bool {
        self.0.contains(origin)
    }
}

pub(crate) async fn check_origin(
    State(origins): State<DashboardOrigins>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let mut origins_header = req.headers().get_all(header::ORIGIN).iter();
    if origins_header
        .next()
        .is_some_and(|origin| !origins.includes(origin) || origins_header.next().is_some())
    {
        return error(
            StatusCode::FORBIDDEN,
            "origin_not_allowed",
            "Browser origin is not allowed",
        );
    }
    next.run(req).await
}

#[derive(OpenApi)]
#[openapi(
    info(title = "Noite Runner API", version = "1"),
    components(schemas(ErrorBody))
)]
struct RunnerApi;

/// The merged API contract, serialized once: every `/api/v1/openapi.json`
/// read would otherwise re-merge the module documents and re-serialize the
/// whole value per request — and the route needs no grant, so anyone can
/// trigger that work. The schema only changes with a new build, so a
/// process-lifetime cache is exact.
static OPENAPI_JSON: std::sync::LazyLock<bytes::Bytes> = std::sync::LazyLock::new(|| {
    bytes::Bytes::from(serde_json::to_vec(&build_openapi()).expect("openapi serializes"))
});

fn build_openapi() -> utoipa::openapi::OpenApi {
    let mut api = RunnerApi::openapi();
    api.merge(farol_projects::ProjectApi::openapi());
    api.merge(farol_alerts::AlertsApi::openapi());
    api.merge(farol_console::ConsoleApi::openapi());
    api.merge(farol_audit::AuditApi::openapi());
    api.merge(farol_grants::GrantsApi::openapi());
    api.merge(farol_ops::OpsApi::openapi());
    api.merge(farol_builds::BuildsApi::openapi());
    api.merge(farol_commits::CommitsApi::openapi());
    api.merge(farol_fence::FenceApi::openapi());
    api.merge(farol_pairing::PairingApi::openapi());
    api.merge(farol_replay::ReplayApi::openapi());
    api.merge(farol_previews::PreviewApi::openapi());
    api.merge(farol_sandbox::SandboxApi::openapi());
    api.merge(farol_snapshots::SnapshotApi::openapi());
    api.merge(farol_streams::StreamsApi::openapi());
    api.merge(farol_transfer::TransferApi::openapi());
    api.merge(farol_usage::UsageApi::openapi());
    api.merge(farol_workflows::WorkflowsApi::openapi());
    api.merge(farol_data::DataApi::openapi());
    api.merge(farol_kv::KvApi::openapi());
    api.merge(farol_observe::ObserveApi::openapi());
    api.merge(super::farol_auth::AuthApi::openapi());
    api.merge(super::farol_oauth::OAuthApi::openapi());
    api.merge(crate::identity::admin::IdentityApi::openapi());
    api.components
        .get_or_insert_with(Default::default)
        .add_security_scheme(
            "grant",
            SecurityScheme::Http(HttpBuilder::new().scheme(HttpAuthScheme::Bearer).build()),
        );
    api
}

async fn openapi() -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        axum::body::Body::from(OPENAPI_JSON.clone()),
    )
        .into_response()
}

/// The dashboard-origins CORS layer both fetch surfaces share: exact
/// dashboard origins only (never `*`), so the browser dashboard can fetch
/// discovery, token, revocation, and invites cross-origin while any other
/// origin gets no `Access-Control-Allow-Origin` at all. Top-level
/// navigations (authorize, consent, auth pages) never need it.
pub(crate) fn dashboard_cors(origins: &DashboardOrigins) -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate({
            let origins = origins.clone();
            move |origin, _| origins.includes(origin)
        }))
        .allow_methods([
            Method::GET,
            Method::HEAD,
            Method::POST,
            Method::PATCH,
            Method::PUT,
            Method::DELETE,
        ])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            HeaderName::from_static("mcp-protocol-version"),
            HeaderName::from_static("idempotency-key"),
        ])
}

pub(super) fn router(state: &AppState, origins: DashboardOrigins) -> Router<AppState> {
    // Stack spec §4.10: every refused surface keeps its routes mounted but
    // answers 404 in hosted tenancy (the guard is a no-op otherwise), so
    // the refusal is mechanical at the router and covered by
    // `farol_hosted` tests. The guard layers sit inside the scoped-grant
    // layer, so unauthenticated callers still read 401 first.
    let refuse = || middleware::from_fn_with_state(state.clone(), farol_hosted::refuse_hosted);
    Router::new()
        .merge(farol_projects::router())
        .merge(farol_console::router())
        .merge(farol_audit::router())
        .merge(farol_builds::router())
        .merge(farol_commits::router())
        .merge(farol_fence::router())
        .merge(farol_grants::router())
        .merge(farol_previews::router())
        .merge(farol_ops::router())
        .merge(farol_replay::router().route_layer(refuse()))
        .merge(farol_sandbox::router().route_layer(refuse()))
        .merge(farol_snapshots::router())
        .merge(farol_streams::router())
        .merge(farol_transfer::router())
        .merge(farol_usage::router())
        .merge(farol_workflows::router())
        .merge(farol_data::router())
        .merge(farol_kv::router())
        .merge(farol_alerts::router())
        .merge(farol_observe::router())
        .merge(farol_pairing::authenticated_router().route_layer(refuse()))
        // Invites mint human access: operator-only over loopback on hosted
        // installs, untouched elsewhere.
        .merge(super::farol_auth::authenticated_router().route_layer(
            middleware::from_fn_with_state(state.clone(), farol_hosted::loopback_only),
        ))
        .merge(super::farol_oauth::authenticated_router().route_layer(refuse()))
        .merge(crate::identity::admin::router())
        .merge(
            Router::new()
                .farol_route("/mcp", post(farol_mcp::handle))
                .route_layer(refuse()),
        )
        .route_layer(middleware::from_fn_with_state(state.clone(), grant))
        .merge(farol_pairing::router().route_layer(refuse()))
        .merge(farol_replay::public_router().route_layer(refuse()))
        // `/api/v1/me` accepts either a grant bearer or a runner session
        // cookie, so it authenticates inside the handler rather than behind
        // the single-bearer grant layer.
        .route("/api/v1/me", get(farol_console::me_handler))
        // The OpenAPI document is static — the same bytes as the committed
        // snapshot — so third-party clients fetch it before pairing. Still
        // behind the origin allowlist and CORS below, just not the grant.
        .route("/api/v1/openapi.json", get(openapi))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .layer(middleware::from_fn(response_policy))
        .layer(dashboard_cors(&origins))
        .layer(middleware::from_fn_with_state(origins, check_origin))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    async fn project_reader(h: &Harness, project: &str) -> String {
        let token = authority::mint_bearer();
        let now = crate::models::now_iso();
        sqlx::query("INSERT INTO principal (id, kind, created_at) VALUES ('agent', 'agent', ?)")
            .bind(&now)
            .execute(&h.state.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO grant (id, principal_id, token_digest, scopes, resource_type, project_id, created_at) VALUES ('reader', 'agent', ?, '[\"project:read\"]', 'project', ?, ?)")
            .bind(authority::bearer_digest(&token))
            .bind(project)
            .bind(now)
            .execute(&h.state.pool)
            .await
            .unwrap();
        token
    }

    async fn request(h: &Harness, req: Request) -> (StatusCode, Value) {
        let res = h.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), 512 * 1024)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    fn rpc(tool: &str, args: Value, token: &str) -> Request {
        Request::post("/api/v1/mcp")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "jsonrpc": "2.0", "id": 13, "method": "tools/call",
                    "params": {"name": tool, "arguments": args}
                })
                .to_string(),
            ))
            .unwrap()
    }

    #[tokio::test]
    async fn mcp_unauthorized_points_at_protected_resource() {
        // MCP clients discover the authorization server from the 401
        // itself (RFC 9728 §5.1); every other API route keeps the plain
        // realm challenge the installed CLI contract pins.
        let h = Harness::new().await;
        let res = h
            .router
            .clone()
            .oneshot(
                axum::http::Request::post("/api/v1/mcp")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        let challenge = res
            .headers()
            .get(axum::http::header::WWW_AUTHENTICATE)
            .expect("challenge")
            .to_str()
            .expect("ascii")
            .to_string();
        assert_eq!(
            challenge,
            format!(
                "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
                h.state.config.public_api_origin()
            )
        );
        let res = h
            .router
            .clone()
            .oneshot(
                axum::http::Request::get("/api/v1/projects")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            res.headers()
                .get(axum::http::header::WWW_AUTHENTICATE)
                .expect("challenge"),
            "Bearer realm=\"noite\""
        );
        h.finish().await;
    }

    #[tokio::test]
    async fn openapi_document_needs_no_grant() {
        // Third-party clients fetch the static contract before pairing: no
        // bearer, still 200 with the document version.
        let h = Harness::new().await;
        let (status, body) = request(
            &h,
            Request::get("/api/v1/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["info"]["version"], "1");
        assert!(body["paths"]["/api/v1/projects/{project_id}/data/d1"].is_object());
        h.finish().await;
    }

    #[tokio::test]
    async fn rest_and_mcp_share_resource_and_revocation_checks() {
        let h = Harness::new().await;
        let allowed = h.seed_app("allowed").await;
        let unrelated = h.seed_app("unrelated").await;
        let token = project_reader(&h, &allowed.id).await;
        let rest = |id: &str, token: &str| {
            Request::get(format!("/api/v1/projects/{id}"))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap()
        };
        let (status, body) = request(&h, rest(&allowed.id, &token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["id"], allowed.id);
        let (status, body) = request(&h, rpc("list_projects", json!({}), &token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["result"]["structuredContent"]["projects"],
            json!([request(&h, rest(&allowed.id, &token)).await.1])
        );
        let denied = request(&h, rest(&unrelated.id, &token)).await;
        assert_eq!(denied.0, StatusCode::FORBIDDEN);
        let (_, body) = request(
            &h,
            rpc("get_project", json!({"projectId": unrelated.id}), &token),
        )
        .await;
        assert_eq!(body["result"]["isError"], true);
        assert_eq!(
            request(&h, rest(&allowed.id, &h.state.config.runner_token))
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        sqlx::query("UPDATE grant SET revoked_at = ? WHERE id = 'reader'")
            .bind(crate::models::now_iso())
            .execute(&h.state.pool)
            .await
            .unwrap();
        assert_eq!(
            request(&h, rest(&allowed.id, &token)).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            request(&h, rpc("list_projects", json!({}), &token)).await.0,
            StatusCode::UNAUTHORIZED
        );
        h.finish().await;
    }

    #[tokio::test]
    async fn exact_browser_origins_are_checked_before_mcp_dispatch() {
        let h = Harness::with_config(|config| {
            config.dashboard_origins =
                DashboardOrigins::parse(Some("https://dashboard.example")).unwrap();
        })
        .await;
        let app = h.seed_app("web").await;
        let token = project_reader(&h, &app.id).await;
        for (origin, expected) in [
            ("https://dashboard.example.evil", StatusCode::FORBIDDEN),
            ("null", StatusCode::FORBIDDEN),
            ("https://dashboard.example", StatusCode::OK),
            ("https://app.noite.now", StatusCode::OK),
        ] {
            let mut req = rpc("list_projects", json!({}), &token);
            req.headers_mut()
                .insert(header::ORIGIN, HeaderValue::from_static(origin));
            let res = h.router.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), expected);
            if expected == StatusCode::OK {
                assert_eq!(res.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);
            } else {
                assert!(!res
                    .headers()
                    .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
            }
        }
        h.finish().await;
    }

    /// Committed OpenAPI snapshot the browser-direct dashboard types against.
    ///
    /// Compares `openapi/v1.json` (crate-relative) against the same
    /// `openapi()` document the router serves at `GET /api/v1/openapi.json`,
    /// so the file the dashboard's `api.test.ts` pins always matches the
    /// served contract. Deterministic pretty JSON: re-running with no route
    /// changes compares byte-identical output. After changing any route or DTO,
    /// run `UPDATE_OPENAPI=1 cargo test --locked openapi_snapshot` and stage
    /// the result; without that env var a stale snapshot fails instead of
    /// being silently rewritten.
    #[tokio::test]
    async fn openapi_snapshot() {
        let api = serde_json::to_value(build_openapi()).unwrap();
        let json = serde_json::to_string_pretty(&api).unwrap() + "\n";
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("openapi/v1.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        if std::env::var("UPDATE_OPENAPI").is_ok_and(|v| v == "1") {
            std::fs::write(&path, &json).unwrap();
        } else {
            assert_eq!(
                current, json,
                "openapi/v1.json is stale: re-run with UPDATE_OPENAPI=1 and stage the result"
            );
        }
        let served = serde_json::to_value(&api).unwrap();
        for route in [
            "/api/v1/projects",
            "/api/v1/projects/{project_id}/labels",
            "/api/v1/grants",
            "/api/v1/audit",
            "/api/v1/projects/{project_id}",
            "/api/v1/projects/{project_id}/deployments",
            "/api/v1/projects/{project_id}/deployments/{deployment_id}",
            "/api/v1/projects/{project_id}/targets",
            "/api/v1/projects/{project_id}/metrics",
            "/api/v1/projects/{project_id}/metrics/breakdown",
            "/api/v1/projects/{project_id}/metrics/version",
            "/api/v1/projects/{project_id}/logs",
            "/api/v1/projects/{project_id}/errors",
            "/api/v1/projects/{project_id}/errors/{fingerprint}",
            "/api/v1/projects/{project_id}/env",
            "/api/v1/projects/{project_id}/env/{name}",
            "/api/v1/projects/{project_id}/settings",
            "/api/v1/projects/{project_id}/domains",
            "/api/v1/projects/{project_id}/domains/verify",
            "/api/v1/projects/{project_id}/domains/{hostname}",
            "/api/v1/projects/{project_id}/limits",
            "/api/v1/projects/{project_id}/rollback",
            "/api/v1/projects/{project_id}/sync-status",
            "/api/v1/pairing/token",
            "/api/v1/pairing/revoke",
            "/api/v1/replays",
            "/api/v1/replays/{replay_id}",
            "/api/v1/events/stream",
            "/api/v1/projects/{project_id}/logs/stream",
            "/api/v1/projects/{project_id}/deployments/{deployment_id}/stream",
            "/api/v1/projects/{project_id}/data/d1",
            "/api/v1/projects/{project_id}/data/d1/{database}/tables",
            "/api/v1/projects/{project_id}/data/d1/{database}/tables/{table}/schema",
            "/api/v1/projects/{project_id}/data/d1/{database}/tables/{table}/rows",
            "/api/v1/projects/{project_id}/data/d1/{database}/write",
            "/api/v1/projects/{project_id}/data/d1/{database}/delete-rows",
            "/api/v1/projects/{project_id}/data/d1/{database}/query",
            "/api/v1/projects/{project_id}/data/do",
            "/api/v1/projects/{project_id}/data/do/{class}",
            "/api/v1/projects/{project_id}/data/r2",
            "/api/v1/projects/{project_id}/data/r2/{bucket}",
            "/api/v1/projects/{project_id}/data/r2/{bucket}/object",
            "/api/v1/projects/{project_id}/data/r2/{bucket}/object/raw",
            "/api/v1/projects/{project_id}/data/r2/{bucket}/delete",
            "/api/v1/projects/{project_id}/builds",
            "/api/v1/projects/{project_id}/builds/{build_id}",
            "/api/v1/projects/{project_id}/builds/{build_id}/log",
            "/api/v1/projects/{project_id}/commits",
            "/api/v1/projects/{project_id}/commits/{sha}",
            "/api/v1/projects/{project_id}/promote",
            "/api/v1/projects/{project_id}/drafts/{draft_id}",
            "/api/v1/projects/{project_id}/tree",
            "/api/v1/projects/{project_id}/files/{path}",
            "/api/v1/projects/{project_id}/search",
            "/api/v1/projects/{project_id}/history",
            "/api/v1/projects/{project_id}/diff",
            "/api/v1/projects/{project_id}/archives",
            "/api/v1/projects/{project_id}/quiesce",
            "/api/v1/projects/{project_id}/resume",
        ] {
            assert!(
                served
                    .pointer(&format!("/paths/{}", route.replace('/', "~1")))
                    .is_some(),
                "served OpenAPI is missing {route}"
            );
        }
    }

    /// Every `$ref` must resolve inside the served document, and the diff
    /// `mode` parameter must point at the shipped enum: byte equality with
    /// the snapshot cannot tell a dangling reference from a valid one, and
    /// an unresolvable `mode` leaves SDK generators without an enum.
    #[test]
    fn openapi_refs_resolve_and_diff_mode_is_the_shipped_enum() {
        fn assert_refs_resolve(value: &Value, api: &Value, at: &str) {
            match value {
                Value::Object(map) => {
                    if let Some(Value::String(reference)) = map.get("$ref") {
                        let pointer = reference
                            .strip_prefix('#')
                            .unwrap_or_else(|| panic!("{at}: non-local $ref {reference}"));
                        assert!(
                            api.pointer(pointer).is_some(),
                            "{at}: dangling $ref {reference}"
                        );
                    }
                    for (key, child) in map {
                        assert_refs_resolve(child, api, &format!("{at}/{key}"));
                    }
                }
                Value::Array(items) => {
                    for (index, child) in items.iter().enumerate() {
                        assert_refs_resolve(child, api, &format!("{at}/{index}"));
                    }
                }
                _ => {}
            }
        }

        let api = serde_json::to_value(build_openapi()).unwrap();
        assert_refs_resolve(&api, &api, "");
        let parameters = api
            .pointer("/paths/~1api~1v1~1projects~1{project_id}~1diff/get/parameters")
            .and_then(Value::as_array)
            .expect("diff parameters");
        let mode = parameters
            .iter()
            .find(|param| param["name"] == "mode")
            .expect("mode parameter");
        let reference = mode
            .pointer("/schema/$ref")
            .and_then(Value::as_str)
            .expect("mode schema ref");
        let schema = api
            .pointer(reference.strip_prefix('#').expect("local ref"))
            .expect("mode schema resolves");
        assert_eq!(
            schema["enum"],
            json!(["three-dot", "two-dot"]),
            "mode must resolve to the shipped DiffMode enum"
        );
        let file_parameters = api
            .pointer("/paths/~1api~1v1~1projects~1{project_id}~1files~1{path}/get/parameters")
            .and_then(Value::as_array)
            .expect("file parameters");
        for tree_only in ["lines", "prefix"] {
            assert!(
                !file_parameters
                    .iter()
                    .any(|param| param["name"] == tree_only),
                "the file read must not advertise tree-only `{tree_only}`"
            );
        }
    }

    #[tokio::test]
    async fn canonical_v1_mirrors_farol_routes_auth_and_openapi() {
        let h = Harness::new().await;
        let allowed = h.seed_app("v1-allowed").await;
        let unrelated = h.seed_app("v1-other").await;
        let token = project_reader(&h, &allowed.id).await;

        // OpenAPI serves version "1" with canonical /api/v1/ paths only.
        let (st, doc) = request(
            &h,
            Request::get("/api/v1/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(doc["info"]["version"], "1");
        let paths = doc["paths"].as_object().expect("paths object");
        assert!(paths.contains_key("/api/v1/projects/{project_id}/data/d1"));
        assert!(paths.keys().any(|k| k.starts_with("/api/v1/")));
        assert!(!paths.keys().any(|k| k.starts_with("/v2/")));

        // /api/v1/mcp advertises RFC 9728 resource_metadata; /api/v1/projects keeps plain realm.
        let res = h
            .router
            .clone()
            .oneshot(Request::post("/api/v1/mcp").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert!(res.headers()[header::WWW_AUTHENTICATE]
            .to_str()
            .unwrap()
            .contains("/.well-known/oauth-protected-resource"));

        let res = h
            .router
            .clone()
            .oneshot(
                Request::get("/api/v1/projects")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            res.headers()[header::WWW_AUTHENTICATE],
            "Bearer realm=\"noite\""
        );

        // Scoped grant authorization and cross-project isolation apply identically on /v1/*.
        let (st, body) = request(
            &h,
            Request::get(format!("/api/v1/projects/{}", allowed.id))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["id"], allowed.id);

        let (st, _) = request(
            &h,
            Request::get(format!("/api/v1/projects/{}", unrelated.id))
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // /v1/projects/{id}/commits sits on commit_router (grant-protected, large-body budget).
        let (st, _) = request(
            &h,
            Request::post(format!("/api/v1/projects/{}/commits", allowed.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        // Legacy /v1/apps and internal /v1/edge/* still coexist without route or auth conflict.
        let (st, _) = request(
            &h,
            Request::get("/v1/apps")
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {}", h.state.config.runner_token),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let res = h
            .router
            .clone()
            .oneshot(
                Request::get("/v1/edge/fallback")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(res.status(), StatusCode::UNAUTHORIZED);
        h.finish().await;
    }

    #[tokio::test]
    async fn retired_v2_routes_are_gone() {
        let h = Harness::new().await;
        for (method, path) in [
            ("GET", "/v2/projects"),
            ("POST", "/v2/mcp"),
            ("GET", "/v2/openapi.json"),
            ("POST", "/v2/pairing/token"),
            ("GET", "/v2/invites"),
            ("GET", "/v2/oidc-trust"),
        ] {
            let res = h
                .router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{method} {path}");
        }
        h.finish().await;
    }

    #[tokio::test]
    async fn hosted_refusals_apply_identically_on_v1_routes() {
        let h = Harness::with_config(|config| {
            config.tenancy = crate::config::Tenancy::Hosted;
        })
        .await;
        let app = h.seed_app("v1-hosted").await;
        let token = project_reader(&h, &app.id).await;
        for (method, path) in [
            ("POST", "/api/v1/mcp"),
            ("GET", "/api/v1/replays"),
            ("POST", "/api/v1/pairing/token"),
            ("POST", "/api/v1/pairing/revoke"),
            ("GET", "/api/v1/oidc-trust"),
        ] {
            let res = h
                .router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{method} {path}");
        }
        h.finish().await;
    }
}
