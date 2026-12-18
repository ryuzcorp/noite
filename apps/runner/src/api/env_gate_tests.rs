//! Environment edge tests (`host/edge.rs` + `host/env_gate.rs` against a real
//! database): the TLS ask gate's allow/deny for environment hosts, the gate's
//! redirect for unauthenticated visitors, the token → cookie round trip, and
//! the `environments.grant` transports.

use std::collections::HashMap;

use axum::{
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::json;
use tower::ServiceExt as _;

use crate::api::tests::Harness;
use crate::authority::{self, Resource, Scope};
use crate::host::env_gate;
use crate::host::preview_auth::{
    flat_host_shadowed, flat_preview_hostname, resolve_environment_route,
};
use crate::models::{App, Environment, EnvironmentKind};
use crate::AppState;

const ENV_HOST: &str = "feat-x.test.localhost";

/// One deployed, members-only environment (the create defaults), reached at
/// `<label>.test.localhost`.
async fn seed_environment(harness: &Harness, app: &App, label: &str) -> Environment {
    let env = crate::db::create_environment(
        &harness.state.pool,
        &harness.state.config,
        crate::db::NewEnvironment {
            app_id: &app.id,
            slug: &app.slug,
            label,
            kind: EnvironmentKind::Branch,
            git_ref: &format!("refs/heads/{label}"),
            created_by: "user-1",
            listen: 30010,
            internal: 30011,
        },
    )
    .await
    .expect("seed environment");
    crate::db::environments::mark_environment_deployed(&harness.state.pool, &env.id, "abc1234")
        .await
        .expect("mark deployed");
    crate::db::get_environment(&harness.state.pool, &env.id)
        .await
        .expect("read back")
        .expect("environment row")
}

/// The headers Caddy's `forward_auth` sends the gate for a request on an
/// environment host.
fn caddy_headers(host: &str, uri: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let mut put = |name: &'static str, value: String| {
        headers.insert(
            HeaderName::from_static(name),
            HeaderValue::from_str(&value).expect("header value"),
        );
    };
    put("x-forwarded-host", host.to_string());
    put("x-forwarded-proto", "http".into());
    put("x-forwarded-uri", uri.into());
    headers
}

fn cookie_header(value: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("{}={value}", env_gate::COOKIE_NAME)).expect("cookie header")
}

async fn tls_ask(state: &AppState, domain: &str) -> StatusCode {
    crate::host::edge::tls_ask(
        State(state.clone()),
        Query(HashMap::from([("domain".to_string(), domain.to_string())])),
    )
    .await
    .into_response()
    .status()
}

async fn gate(state: &AppState, headers: HeaderMap) -> Response {
    env_gate::env_gate(State(state.clone()), headers).await
}

async fn auth(state: &AppState, headers: HeaderMap, params: &[(&str, &str)]) -> Response {
    let params = params
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    env_gate::env_auth(State(state.clone()), headers, Query(params)).await
}

fn location(resp: &Response) -> String {
    resp.headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

fn set_cookie(resp: &Response) -> String {
    resp.headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

async fn body_text(resp: Response) -> (StatusCode, String) {
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// A human operator principal (passkey ceremony stand-in: the tests mint
/// sessions directly, the same rows the login handlers write).
async fn seed_preview_principal(harness: &Harness, display: &str) -> String {
    let id = crate::models::new_id();
    authority::create_principal(&harness.state.pool, &id, "operator", display)
        .await
        .expect("principal");
    id
}

/// Standing `project:preview` on a project (or on one target when
/// `target` is `Some`): what the session flow authorizes against.
async fn grant_project_preview(
    harness: &Harness,
    principal: &str,
    project: &str,
    target: Option<&str>,
) {
    let resource = match target {
        Some(target) => Resource::Target {
            project_id: project.to_string(),
            target_id: target.to_string(),
        },
        None => Resource::Project {
            project_id: project.to_string(),
        },
    };
    authority::create_entitlement(
        &harness.state.pool,
        &authority::NewEntitlement {
            principal_id: principal.to_string(),
            label: "test-preview".to_string(),
            scopes: vec![Scope::ProjectPreview],
            resource,
        },
    )
    .await
    .expect("entitlement");
}

async fn session_cookie_for(harness: &Harness, principal: &str) -> String {
    authority::operator::link_test_identity(&harness.state.pool, principal).await;
    let (_, token) = authority::create_session(
        &harness.state.pool,
        principal,
        chrono::Utc::now().timestamp_millis(),
    )
    .await
    .expect("session");
    format!("{}={token}", authority::SESSION_COOKIE)
}

/// The retired `/v2/preview-auth` alias no longer mounts a route.
#[tokio::test]
async fn legacy_v2_preview_auth_alias_is_retired() {
    let h = Harness::new().await;
    let res = h
        .router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v2/preview-auth?host=feature.test.localhost&return=%2F")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("preview-auth alias");
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert!(
        !location(&res).starts_with("/auth/signin"),
        "{}",
        location(&res)
    );
    h.finish().await;
}

/// `GET /api/v1/preview-auth?host=&return=` (`return` pre-encoded by the
/// caller), optionally carrying the session cookie.
async fn issue(harness: &Harness, host: &str, ret: &str, cookie: Option<&str>) -> Response {
    let mut builder =
        Request::builder().uri(format!("/api/v1/preview-auth?host={host}&return={ret}"));
    if let Some(cookie) = cookie {
        builder = builder.header("cookie", cookie);
    }
    harness
        .router
        .clone()
        .oneshot(builder.body(Body::empty()).expect("request"))
        .await
        .expect("preview-auth")
}

/// `GET /v1/edge/preview-auth?code=` as Caddy calls it on the preview host.
async fn exchange(harness: &Harness, host: &str, code: &str) -> Response {
    let mut request = Request::builder()
        .uri(format!("/v1/edge/preview-auth?code={code}"))
        .body(Body::empty())
        .expect("request");
    for (name, value) in caddy_headers(host, "/__noite/preview-auth") {
        if let Some(name) = name {
            request.headers_mut().insert(name, value);
        }
    }
    harness
        .router
        .clone()
        .oneshot(request)
        .await
        .expect("preview exchange")
}

fn code_from_location(dest: &str) -> String {
    dest.rsplit("code=")
        .next()
        .expect("code in location")
        .to_string()
}

fn preview_cookie_value(resp: &Response) -> String {
    set_cookie(resp)
        .split(';')
        .next()
        .and_then(|pair| pair.split_once('='))
        .map(|(_, v)| v.to_string())
        .expect("preview cookie value")
}

/// The gate's verdict for one preview cookie value on one host.
async fn gated_with_cookie(state: &AppState, host: &str, value: &str) -> StatusCode {
    let mut headers = caddy_headers(host, "/dash");
    headers.insert("cookie", cookie_header(value));
    gate(state, headers).await.status()
}

/// Issue a code and exchange it: the admitted cookie value. The exchange
/// must answer 302 — callers use this only on the happy path.
async fn issue_and_exchange(harness: &Harness, host: &str, cookie: &str) -> String {
    let dest = location(&issue(harness, host, "%2Fdash", Some(cookie)).await);
    let exchanged = exchange(harness, host, &code_from_location(&dest)).await;
    assert_eq!(exchanged.status(), StatusCode::FOUND);
    preview_cookie_value(&exchanged)
}

/// The gate's verdict for one bearer credential on one preview host.
async fn gated_with_bearer(state: &AppState, bearer: &str, host: &str) -> StatusCode {
    let mut headers = caddy_headers(host, "/dash");
    headers.insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {bearer}")).expect("bearer"),
    );
    gate(state, headers).await.status()
}

#[tokio::test]
async fn tls_ask_admits_existing_environment_hosts_only() {
    let harness = Harness::new().await;
    let app = harness.seed_app("test").await;
    let env = seed_environment(&harness, &app, "feat-x").await;
    let state = &harness.state;

    // An existing environment host is ours: one certificate per environment,
    // so the ask gate must admit it even before the fleet's first request.
    assert_eq!(tls_ask(state, ENV_HOST).await, StatusCode::OK);
    assert_eq!(
        tls_ask(state, "feat-x.test.localhost:443").await,
        StatusCode::OK
    );
    // A label no environment owns mints nothing, nor does a foreign base.
    assert_eq!(
        tls_ask(state, "nope.test.localhost").await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        tls_ask(state, "preview.test.localhost").await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        tls_ask(state, "app-0.test.localhost").await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        tls_ask(state, "feat-x.test.noite.now").await,
        StatusCode::NOT_FOUND
    );
    // The tenant host stays a tenant host: this app has no deploy yet.
    assert_eq!(
        tls_ask(state, "test.localhost").await,
        StatusCode::NOT_FOUND
    );
    // Deleting the environment takes its host away with it.
    crate::db::delete_environment_row(&state.pool, &env.id)
        .await
        .expect("delete");
    assert_eq!(tls_ask(state, ENV_HOST).await, StatusCode::NOT_FOUND);
    harness.finish().await;
}

#[tokio::test]
async fn the_gate_redirects_unauthenticated_visitors() {
    let harness = Harness::new().await;
    let app = harness.seed_app("test").await;
    let env = seed_environment(&harness, &app, "feat-x").await;
    let state = &harness.state;

    // No cookie and no bearer: the visitor is sent to the runner-owned
    // authorize endpoint with the preview host and the exact path they
    // asked for (stack spec §5.3).
    let resp = gate(state, caddy_headers(ENV_HOST, "/dash?tab=1")).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(
        location(&resp),
        format!(
            "http://api.localhost:9080/api/v1/preview-auth?host={ENV_HOST}&return=%2Fdash%3Ftab%3D1"
        )
    );
    // A tampered or foreign cookie is the same as none.
    for value in ["garbage", "other-env.9999999999.deadbeef"] {
        let mut headers = caddy_headers(ENV_HOST, "/");
        headers.insert("cookie", cookie_header(value));
        assert_eq!(gate(state, headers).await.status(), StatusCode::FOUND);
    }
    // A cookie this runner minted admits the request (200 → Caddy proxies on).
    let mut headers = caddy_headers(ENV_HOST, "/dash");
    headers.insert(
        "cookie",
        cookie_header(&env_gate::mint_cookie(&state.config, &env.id)),
    );
    assert_eq!(gate(state, headers).await.status(), StatusCode::OK);
    // A label with no environment, and a cookie for another environment, are
    // not routed at all: the gate fails closed.
    assert_eq!(
        gate(state, caddy_headers("nope.test.localhost", "/"))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let mut headers = caddy_headers(ENV_HOST, "/");
    headers.insert(
        "cookie",
        cookie_header(&env_gate::mint_cookie(&state.config, "other-env")),
    );
    assert_eq!(gate(state, headers).await.status(), StatusCode::FOUND);
    // A public environment renders no gate; a direct call admits too.
    crate::db::set_environment_public(&state.pool, &env.id, true)
        .await
        .expect("public");
    assert_eq!(
        gate(state, caddy_headers(ENV_HOST, "/")).await.status(),
        StatusCode::OK
    );
    harness.finish().await;
}

#[tokio::test]
async fn the_hand_back_sets_a_host_only_cookie() {
    let harness = Harness::new().await;
    let app = harness.seed_app("test").await;
    let env = seed_environment(&harness, &app, "feat-x").await;
    let state = &harness.state;
    let token = env_gate::mint_grant(&state.config, &env.id, "user-1");

    // The grant redirect: token + the path it asked for.
    let resp = auth(
        state,
        caddy_headers(ENV_HOST, "/__noite/auth"),
        &[("token", &token), ("return", "/dash?tab=1")],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(location(&resp), "/dash?tab=1");
    let cookie = set_cookie(&resp);
    assert!(
        cookie.starts_with(&format!("{}={}", env_gate::COOKIE_NAME, env.id)),
        "{cookie}"
    );
    assert!(cookie.contains("HttpOnly"), "{cookie}");
    assert!(cookie.contains("SameSite=Lax"), "{cookie}");
    assert!(cookie.contains("Path=/"), "{cookie}");
    assert!(!cookie.contains("Domain="), "host-only: {cookie}");
    // The value the browser now holds admits the very next request.
    let value = cookie
        .split(';')
        .next()
        .and_then(|pair| pair.split_once('='))
        .map(|(_, v)| v.to_string())
        .expect("cookie value");
    let mut headers = caddy_headers(ENV_HOST, "/dash");
    headers.insert("cookie", cookie_header(&value));
    assert_eq!(gate(state, headers).await.status(), StatusCode::OK);

    // Only a rooted same-host path is honoured: anything else lands on `/`
    // instead of off the environment.
    for hostile in ["//evil.com", "https://evil.com/x", "/\\evil.com"] {
        let resp = auth(
            state,
            caddy_headers(ENV_HOST, "/__noite/auth"),
            &[("token", &token), ("return", hostile)],
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FOUND);
        assert_eq!(location(&resp), "/", "{hostile}");
    }
    // Expired, tampered or foreign tokens never set a cookie. A second
    // environment on the same app refuses the first environment's token.
    let resp = auth(
        state,
        caddy_headers(ENV_HOST, "/__noite/auth"),
        &[("token", "garbage")],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(set_cookie(&resp).is_empty(), "no cookie on a bad token");
    let mut forged = token.clone().into_bytes();
    forged[0] ^= 0x01;
    let forged = String::from_utf8(forged).expect("utf8");
    let resp = auth(
        state,
        caddy_headers(ENV_HOST, "/__noite/auth"),
        &[("token", &forged)],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let other = seed_environment(&harness, &app, "other").await;
    let token = env_gate::mint_grant(&state.config, &other.id, "user-1");
    let resp = auth(
        state,
        caddy_headers(ENV_HOST, "/__noite/auth"),
        &[("token", &token)],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    harness.finish().await;
}

#[tokio::test]
async fn wake_and_fallback_resolve_environment_hosts() {
    let harness = Harness::new().await;
    let app = harness.seed_app("test").await;
    let env = seed_environment(&harness, &app, "feat-x").await;
    let state = &harness.state;

    // The wake hop routes an environment host to *its* environment. A stopped
    // one refuses the wake (503) instead of the 404 an unknown host gets —
    // which is what proves the host resolved to the environment at all (a
    // tenant lookup would answer 404 for a dotted host). The service layer's
    // own stop path is RunnerEnvironments'; the row is pinned here so the
    // branch is reachable without a fleet.
    sqlx::query("UPDATE environment SET desired_state = 'stopped' WHERE id = ?")
        .bind(&env.id)
        .execute(&state.pool)
        .await
        .expect("stop environment");
    let wake = |host: &str| {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-forwarded-host"),
            HeaderValue::from_str(host).expect("host"),
        );
        crate::host::edge::wake(State(state.clone()), headers)
    };
    assert_eq!(
        wake(ENV_HOST).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        wake("nope.test.localhost").await.status(),
        StatusCode::NOT_FOUND
    );

    // The fallback page answers on the environment's own host: stopped is
    // "Paused", never deployed is "Not deployed yet", and a label no
    // environment owns says so.
    let fallback = |host: &str| {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("host"),
            HeaderValue::from_str(host).expect("host"),
        );
        crate::host::edge::edge_fallback(State(state.clone()), headers)
    };
    let body = |resp: Response| async move {
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, String::from_utf8_lossy(&bytes).to_string())
    };
    let (status, page) = body(fallback(ENV_HOST).await.into_response()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(page.contains("Paused") && page.contains("feat-x"), "{page}");
    sqlx::query("UPDATE environment SET desired_state = 'running' WHERE id = ?")
        .bind(&env.id)
        .execute(&state.pool)
        .await
        .expect("resume environment");
    crate::db::environments::set_environment_asleep(&state.pool, &env.id)
        .await
        .expect("asleep");
    let (status, page) = body(fallback(ENV_HOST).await.into_response()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{page}");
    assert!(page.contains("Starting"), "{page}");
    let (status, page) = body(fallback("wip.test.localhost").await.into_response()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(page.contains("wip"), "{page}");
    harness.finish().await;
}

#[tokio::test]
async fn grant_stays_on_its_app() {
    let harness = Harness::new().await;
    let app = harness.seed_app("test").await;
    let env = seed_environment(&harness, &app, "feat-x").await;
    let path = format!("/v1/apps/{}/environments/{}/grant", app.id, env.id);

    let (status, body) = harness
        .rest("POST", &path, Some(json!({ "userId": "user-1" })))
        .await;
    assert_eq!(status, StatusCode::OK);
    let rest_token = body["token"].as_str().expect("token").to_string();
    assert_eq!(
        env_gate::verify_grant(&harness.state.config, &rest_token),
        Some((env.id.clone(), "user-1".to_string()))
    );

    // A user id is required, and an environment only grants through its own
    // app: another app's id is not a way in.
    let (status, _) = harness
        .rest("POST", &path, Some(json!({ "userId": "" })))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "empty user");
    let other = harness.seed_app("other").await;
    let other_path = format!("/v1/apps/{}/environments/{}/grant", other.id, env.id);
    let (status, _) = harness
        .rest("POST", &other_path, Some(json!({ "userId": "user-1" })))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    harness.finish().await;
}

/// Flat preview hostnames (`<slug-prefix>-p-<hash8>.<base>`, stack spec §5.3)
/// resolve through the same edge the legacy two-level hosts do: the TLS ask
/// gate admits them, the access gate challenges instead of 404ing, the
/// hand-back sets the cookie on the flat host, and the runner-owned
/// preview-auth bounces a valid grant there. A flat host no environment owns
/// is a 404 everywhere, never a bounce.
#[tokio::test]
async fn flat_preview_hostname_serves_through_gate_and_auth() {
    let harness = Harness::new().await;
    let app = harness.seed_app("test").await;
    let env = seed_environment(&harness, &app, "feat-x").await;
    let state = &harness.state;
    let base = state
        .config
        .tenant_bases()
        .first()
        .cloned()
        .expect("tenant base");
    let flat = crate::host::preview_auth::flat_preview_hostname(
        &app.slug,
        &app.id,
        "refs/heads/feat-x",
        &base,
    );
    let unknown = crate::host::preview_auth::flat_preview_hostname(
        &app.slug,
        &app.id,
        "refs/heads/nope",
        &base,
    );

    // The TLS ask gate admits the flat host of an existing environment, and
    // refuses a flat host no environment owns.
    assert_eq!(tls_ask(state, &flat).await, StatusCode::OK);
    assert_eq!(tls_ask(state, &unknown).await, StatusCode::NOT_FOUND);

    // The gate challenges on the flat host (302 to the runner-owned
    // authorize endpoint), never 404s — with the flat host and the
    // requested path — and a valid cookie admits the request.
    let resp = gate(state, caddy_headers(&flat, "/dash?tab=1")).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(
        location(&resp),
        format!(
            "http://api.localhost:9080/api/v1/preview-auth?host={flat}&return=%2Fdash%3Ftab%3D1"
        )
    );
    let mut headers = caddy_headers(&flat, "/dash");
    headers.insert(
        "cookie",
        cookie_header(&env_gate::mint_cookie(&state.config, &env.id)),
    );
    assert_eq!(gate(state, headers).await.status(), StatusCode::OK);
    // An unknown flat host is not routed at all.
    assert_eq!(
        gate(state, caddy_headers(&unknown, "/")).await.status(),
        StatusCode::NOT_FOUND
    );

    // The hand-back sets the host-only cookie on the flat host, and the
    // cookie it sets admits the very next request there.
    let token = env_gate::mint_grant(&state.config, &env.id, "user-1");
    let resp = auth(
        state,
        caddy_headers(&flat, "/__noite/auth"),
        &[("token", &token), ("return", "/dash")],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(location(&resp), "/dash");
    let value = set_cookie(&resp)
        .split(';')
        .next()
        .and_then(|pair| pair.split_once('='))
        .map(|(_, v)| v.to_string())
        .expect("cookie value");
    let mut headers = caddy_headers(&flat, "/dash");
    headers.insert("cookie", cookie_header(&value));
    assert_eq!(gate(state, headers).await.status(), StatusCode::OK);

    // The runner-owned preview-auth issues a one-time code for either of
    // the environment's own hosts (flat or legacy) when the session holds
    // preview access. No session, and an unknown host, never mint.
    let principal = seed_preview_principal(&harness, "flat-viewer").await;
    grant_project_preview(&harness, &principal, &app.id, None).await;
    let cookie = session_cookie_for(&harness, &principal).await;
    for host in [&flat, ENV_HOST] {
        let resp = issue(&harness, host, "%2Fdash", Some(&cookie)).await;
        assert_eq!(resp.status(), StatusCode::FOUND, "{host}");
        let dest = location(&resp);
        assert!(
            dest.starts_with(&format!("http://{host}/__noite/preview-auth?code=")),
            "{dest}"
        );
    }
    // No session: the sign-in page with a same-origin hop back.
    let resp = issue(&harness, &flat, "%2Fdash", None).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let dest = location(&resp);
    assert!(
        dest.starts_with("/auth/signin?next=%2Fapi%2Fv1%2Fpreview-auth"),
        "{dest}"
    );
    assert!(!dest.contains("://"), "no absolute URL in next: {dest}");
    // Unknown host with a live session: 404, never a bounce.
    let resp = issue(&harness, &unknown, "%2Fdash", Some(&cookie)).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    harness.finish().await;
}

/// A flat host taken by a tenant slug host (a pre-reservation legacy row of
/// the flat shape) belongs to the tenant everywhere: the resolver skips it
/// and preview-auth refuses the bounce, so a grant token never lands on a
/// tenant-owned host. The legacy two-level host keeps resolving.
#[tokio::test]
async fn shadowed_flat_host_resolves_nowhere_and_bounces_nowhere() {
    let harness = Harness::new().await;
    let app = harness.seed_app("shadowed").await;
    let _env = seed_environment(&harness, &app, "feat-x").await;
    let state = &harness.state;
    let bases = state.config.tenant_bases();
    let base = bases.first().cloned().expect("tenant base");
    let flat = flat_preview_hostname(&app.slug, &app.id, "refs/heads/feat-x", &base);
    let label = flat
        .strip_suffix(&format!(".{base}"))
        .expect("flat host hangs under the base");
    // Before the collision the flat host resolves to the environment.
    assert!(
        resolve_environment_route(&state.pool, &bases, &flat)
            .await
            .is_some(),
        "unshadowed flat host resolves"
    );
    harness.seed_app(label).await;
    assert!(
        flat_host_shadowed(&state.pool, &bases, &flat)
            .await
            .expect("shadow read"),
        "tenant slug of the flat shape shadows the host"
    );
    // The bearer endpoint reports the same rule to the control UI.
    let (status, body) = harness
        .rest(
            "GET",
            &format!("/v1/preview-host-shadowed?host={flat}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "shadowed": true }));
    // The resolver hands the host to the tenant: no environment route.
    assert!(
        resolve_environment_route(&state.pool, &bases, &flat)
            .await
            .is_none(),
        "shadowed flat host resolves nowhere"
    );
    // The legacy host is unaffected (two labels can never be a slug host).
    let legacy = format!("feat-x.{}.{base}", app.slug);
    assert!(
        resolve_environment_route(&state.pool, &bases, &legacy)
            .await
            .is_some(),
        "legacy host keeps resolving"
    );
    // A session with preview access still bounces nowhere on the lost
    // host: the resolver hands it to the tenant, so authorize 404s — while
    // the legacy host keeps issuing codes.
    let principal = seed_preview_principal(&harness, "shadowed-viewer").await;
    grant_project_preview(&harness, &principal, &app.id, None).await;
    let cookie = session_cookie_for(&harness, &principal).await;
    let resp = issue(&harness, &flat, "%2Fdash", Some(&cookie)).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let resp = issue(&harness, &legacy, "%2Fdash", Some(&cookie)).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let dest = location(&resp);
    assert!(
        dest.starts_with(&format!("http://{legacy}/__noite/preview-auth?code=")),
        "{dest}"
    );
    harness.finish().await;
}

/// A flat preview host belongs to exactly one project: a gate cookie or a
/// bearer grant minted for another project's environment challenges there.
/// The host resolves to its own environment, so no credential can cross.
#[tokio::test]
async fn flat_preview_host_rejects_another_projects_credentials() {
    let harness = Harness::new().await;
    let alpha = harness.seed_app("alpha").await;
    let beta = harness.seed_app("beta").await;
    let alpha_env = seed_environment(&harness, &alpha, "feat").await;
    let beta_env = seed_environment(&harness, &beta, "feat").await;
    let state = &harness.state;
    let bases = state.config.tenant_bases();
    let base = bases.first().cloned().expect("tenant base");
    let alpha_host = flat_preview_hostname(&alpha.slug, &alpha.id, "refs/heads/feat", &base);
    let beta_host = flat_preview_hostname(&beta.slug, &beta.id, "refs/heads/feat", &base);
    assert_ne!(alpha_host, beta_host);

    // Each flat host resolves to its own environment, never the other's.
    let alpha_route = resolve_environment_route(&state.pool, &bases, &alpha_host)
        .await
        .expect("alpha flat route");
    assert_eq!(alpha_route.id, alpha_env.id);
    let beta_route = resolve_environment_route(&state.pool, &bases, &beta_host)
        .await
        .expect("beta flat route");
    assert_eq!(beta_route.id, beta_env.id);

    // A gate cookie bound to beta's environment challenges on alpha's flat
    // host and still admits on beta's own.
    let cookie = env_gate::mint_cookie(&state.config, &beta_env.id);
    assert_eq!(
        gated_with_cookie(state, &alpha_host, &cookie).await,
        StatusCode::FOUND
    );
    assert_eq!(
        gated_with_cookie(state, &beta_host, &cookie).await,
        StatusCode::OK
    );

    // A `project:preview` bearer for beta never admits alpha's flat host.
    let principal = seed_preview_principal(&harness, "beta-agent").await;
    let (_, bearer) = mint_preview_bearer_for(
        &harness,
        &principal,
        &beta.id,
        None,
        vec![Scope::ProjectPreview],
    )
    .await;
    assert_eq!(
        gated_with_bearer(state, &bearer, &alpha_host).await,
        StatusCode::FOUND
    );
    assert_eq!(
        gated_with_bearer(state, &bearer, &beta_host).await,
        StatusCode::OK
    );
    harness.finish().await;
}

/// Mint a live bearer grant for tests: returns (grant id, bearer).
async fn mint_preview_bearer_for(
    harness: &Harness,
    principal: &str,
    project: &str,
    target: Option<&str>,
    scopes: Vec<Scope>,
) -> (String, String) {
    let resource = match target {
        Some(target) => Resource::Target {
            project_id: project.to_string(),
            target_id: target.to_string(),
        },
        None => Resource::Project {
            project_id: project.to_string(),
        },
    };
    let (meta, bearer) = authority::create_grant(
        &harness.state.pool,
        &authority::NewGrant {
            principal_id: principal.to_string(),
            label: "test-bearer".to_string(),
            scopes,
            resource,
            expires_at: None,
        },
    )
    .await
    .expect("grant");
    (meta.id, bearer)
}

/// The full browser flow (stack spec §5.3): issue a code with the session,
/// exchange it on the preview host for a host-only cookie, pass the gate,
/// then prove the code is single-use, host-bound, and open-redirect-proof.
#[tokio::test]
async fn preview_browser_flow_issues_exchanges_and_admits() {
    let harness = Harness::new().await;
    let app = harness.seed_app("test").await;
    let _env = seed_environment(&harness, &app, "feat-x").await;
    let _other = seed_environment(&harness, &app, "other").await;
    let state = &harness.state;
    let principal = seed_preview_principal(&harness, "viewer").await;
    grant_project_preview(&harness, &principal, &app.id, None).await;
    let cookie = session_cookie_for(&harness, &principal).await;

    // Issue: a 302 to the preview host hand-back carrying the one-time code.
    let resp = issue(&harness, ENV_HOST, "%2Fdash%3Ftab%3D1", Some(&cookie)).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let dest = location(&resp);
    assert!(
        dest.starts_with(&format!("http://{ENV_HOST}/__noite/preview-auth?code=")),
        "{dest}"
    );
    let code = code_from_location(&dest);
    assert!(code.starts_with("pc_"), "{code}");

    // Exchange: a 302 to the stored return with a host-only cookie.
    let resp = exchange(&harness, ENV_HOST, &code).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(location(&resp), "/dash?tab=1");
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let set = set_cookie(&resp);
    assert!(
        set.starts_with(&format!("{}=", env_gate::COOKIE_NAME)),
        "{set}"
    );
    assert!(set.contains("HttpOnly"), "{set}");
    assert!(set.contains("SameSite=Lax"), "{set}");
    assert!(set.contains("Path=/"), "{set}");
    assert!(!set.contains("Domain="), "host-only: {set}");
    assert!(!set.contains("Secure"), "localhost lane is http: {set}");

    // The cookie admits the very next request on this host.
    let value = preview_cookie_value(&resp);
    let mut headers = caddy_headers(ENV_HOST, "/dash");
    headers.insert("cookie", cookie_header(&value));
    assert_eq!(gate(state, headers).await.status(), StatusCode::OK);

    // Single-use: the exchanged code is spent.
    let (status, page) = body_text(exchange(&harness, ENV_HOST, &code).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{page}");
    assert!(page.contains("already used"), "{page}");

    // Host-bound: a code for another environment's host never exchanges
    // here. Mint on `other`, exchange on the first host.
    let other_host = format!("other.{}.localhost", app.slug);
    let resp = issue(&harness, &other_host, "%2Fdash", Some(&cookie)).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let foreign = code_from_location(&location(&resp));
    assert_eq!(
        exchange(&harness, ENV_HOST, &foreign).await.status(),
        StatusCode::NOT_FOUND
    );
    // Unknown codes are 404 without a verdict to mine.
    assert_eq!(
        exchange(&harness, ENV_HOST, "pc_deadbeef").await.status(),
        StatusCode::NOT_FOUND
    );
    harness.finish().await;
}

/// Open-redirect proofing: hostile `return` values collapse to `/` at
/// mint, and the exchange redirects to the stored path only.
#[tokio::test]
async fn preview_return_collapses_hostile_values() {
    let harness = Harness::new().await;
    let app = harness.seed_app("test").await;
    let _env = seed_environment(&harness, &app, "feat-x").await;
    let principal = seed_preview_principal(&harness, "viewer").await;
    grant_project_preview(&harness, &principal, &app.id, None).await;
    let cookie = session_cookie_for(&harness, &principal).await;
    for hostile in [
        "%2F%2Fevil.com",
        "https%3A%2F%2Fevil.com%2Fx",
        "%2F%5Cevil.com",
        "%2Fdash%23frag",
    ] {
        let resp = issue(&harness, ENV_HOST, hostile, Some(&cookie)).await;
        assert_eq!(resp.status(), StatusCode::FOUND, "{hostile}");
        let code = code_from_location(&location(&resp));
        let resp = exchange(&harness, ENV_HOST, &code).await;
        assert_eq!(resp.status(), StatusCode::FOUND, "{hostile}");
        assert_eq!(location(&resp), "/", "{hostile}");
    }
    harness.finish().await;
}

/// The authorize endpoint authorizes sessions, never bearers: a principal
/// without entitlement gets 403, a bare bearer gets the sign-in page, and
/// an unknown host is a 404 even for a live session.
#[tokio::test]
async fn preview_issue_refuses_without_entitlement_and_ignores_bearers() {
    let harness = Harness::new().await;
    let app = harness.seed_app("test").await;
    let _env = seed_environment(&harness, &app, "feat-x").await;
    let principal = seed_preview_principal(&harness, "stranger").await;
    let cookie = session_cookie_for(&harness, &principal).await;

    // Live session, no entitlement: 403 naming the missing scope.
    let (status, page) = body_text(issue(&harness, ENV_HOST, "%2Fdash", Some(&cookie)).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{page}");
    assert!(page.contains("project:preview"), "{page}");

    // A live bearer with preview access is still not a session: the
    // endpoint answers the sign-in bounce, never a code.
    let operator = seed_preview_principal(&harness, "operator").await;
    grant_project_preview(&harness, &operator, &app.id, None).await;
    let (_, bearer) = mint_preview_bearer_for(
        &harness,
        &operator,
        &app.id,
        None,
        vec![Scope::ProjectPreview],
    )
    .await;
    let resp = harness
        .router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/preview-auth?host={ENV_HOST}&return=%2Fdash"
                ))
                .header("authorization", format!("Bearer {bearer}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("preview-auth");
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert!(
        location(&resp).starts_with("/auth/signin?next="),
        "{}",
        location(&resp)
    );

    // Unknown host with a live, entitled session: 404.
    grant_project_preview(&harness, &principal, &app.id, None).await;
    let resp = issue(&harness, "nope.test.localhost", "%2Fdash", Some(&cookie)).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    harness.finish().await;
}

/// A preview cookie dies on the next request when its standing goes away:
/// revoked entitlement, disabled principal, or an expired row. The gate
/// challenges instead of admitting.
#[tokio::test]
async fn preview_cookie_dies_on_revocation_and_expiry() {
    let harness = Harness::new().await;
    let app = harness.seed_app("test").await;
    let _env = seed_environment(&harness, &app, "feat-x").await;
    let state = &harness.state;
    let principal = seed_preview_principal(&harness, "viewer").await;
    grant_project_preview(&harness, &principal, &app.id, None).await;
    let cookie = session_cookie_for(&harness, &principal).await;

    let now = crate::models::now_iso();

    // Baseline: the cookie admits.
    let value = issue_and_exchange(&harness, ENV_HOST, &cookie).await;
    assert_eq!(
        gated_with_cookie(state, ENV_HOST, &value).await,
        StatusCode::OK
    );

    // Revoke the entitlement: the very next request challenges.
    sqlx::query("UPDATE entitlement SET revoked_at = ? WHERE principal_id = ?")
        .bind(&now)
        .bind(&principal)
        .execute(&state.pool)
        .await
        .expect("revoke");
    assert_eq!(
        gated_with_cookie(state, ENV_HOST, &value).await,
        StatusCode::FOUND
    );
    // And no new code issues either.
    let (status, _) = body_text(issue(&harness, ENV_HOST, "%2Fdash", Some(&cookie)).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Restore standing, mint fresh: disable the principal instead.
    sqlx::query("UPDATE entitlement SET revoked_at = NULL WHERE principal_id = ?")
        .bind(&principal)
        .execute(&state.pool)
        .await
        .expect("restore");
    let value = issue_and_exchange(&harness, ENV_HOST, &cookie).await;
    assert_eq!(
        gated_with_cookie(state, ENV_HOST, &value).await,
        StatusCode::OK
    );
    sqlx::query("UPDATE principal SET disabled_at = ? WHERE id = ?")
        .bind(&now)
        .bind(&principal)
        .execute(&state.pool)
        .await
        .expect("disable");
    assert_eq!(
        gated_with_cookie(state, ENV_HOST, &value).await,
        StatusCode::FOUND
    );
    sqlx::query("UPDATE principal SET disabled_at = NULL WHERE id = ?")
        .bind(&principal)
        .execute(&state.pool)
        .await
        .expect("enable");

    // Expire the row itself: challenges like a revocation.
    let value = issue_and_exchange(&harness, ENV_HOST, &cookie).await;
    assert_eq!(
        gated_with_cookie(state, ENV_HOST, &value).await,
        StatusCode::OK
    );
    sqlx::query("UPDATE preview_session SET expires_at = '2000-01-01T00:00:00.000Z'")
        .execute(&state.pool)
        .await
        .expect("expire");
    assert_eq!(
        gated_with_cookie(state, ENV_HOST, &value).await,
        StatusCode::FOUND
    );
    harness.finish().await;
}

/// Programmatic clients keep working: a live bearer grant with
/// `project:preview` admits through the gate with no cookie. Anything
/// else — wrong scope, wrong target, revoked grant — challenges.
#[tokio::test]
async fn preview_bearer_grant_admits_programmatic_clients() {
    let harness = Harness::new().await;
    let app = harness.seed_app("test").await;
    let _env = seed_environment(&harness, &app, "feat-x").await;
    let _other = seed_environment(&harness, &app, "other").await;
    let state = &harness.state;
    let target =
        crate::deployment_target::ensure_preview_target(&state.pool, &app.id, "refs/heads/feat-x")
            .await
            .expect("target")
            .id;
    let other_target =
        crate::deployment_target::ensure_preview_target(&state.pool, &app.id, "refs/heads/other")
            .await
            .expect("target")
            .id;
    let principal = seed_preview_principal(&harness, "agent").await;

    // Project-scoped preview grant: admits. Read-only grant: challenges.
    let (_, preview) = mint_preview_bearer_for(
        &harness,
        &principal,
        &app.id,
        None,
        vec![Scope::ProjectPreview],
    )
    .await;
    assert_eq!(
        gated_with_bearer(state, &preview, ENV_HOST).await,
        StatusCode::OK
    );
    let (_, reader) = mint_preview_bearer_for(
        &harness,
        &principal,
        &app.id,
        None,
        vec![Scope::ProjectRead],
    )
    .await;
    assert_eq!(
        gated_with_bearer(state, &reader, ENV_HOST).await,
        StatusCode::FOUND
    );

    // Target-scoped grant: admits its own target, challenges the sibling.
    let (_, scoped) = mint_preview_bearer_for(
        &harness,
        &principal,
        &app.id,
        Some(&target),
        vec![Scope::ProjectPreview],
    )
    .await;
    assert_eq!(
        gated_with_bearer(state, &scoped, ENV_HOST).await,
        StatusCode::OK
    );
    let other_host = format!("other.{}.localhost", app.slug);
    assert_eq!(
        gated_with_bearer(state, &scoped, &other_host).await,
        StatusCode::FOUND
    );
    let (_, scoped_other) = mint_preview_bearer_for(
        &harness,
        &principal,
        &app.id,
        Some(&other_target),
        vec![Scope::ProjectPreview],
    )
    .await;
    assert_eq!(
        gated_with_bearer(state, &scoped_other, ENV_HOST).await,
        StatusCode::FOUND
    );

    // Revoked grant: a stale programmatic credential challenges.
    let (grant_id, doomed) = mint_preview_bearer_for(
        &harness,
        &principal,
        &app.id,
        None,
        vec![Scope::ProjectPreview],
    )
    .await;
    assert_eq!(
        gated_with_bearer(state, &doomed, ENV_HOST).await,
        StatusCode::OK
    );
    authority::revoke_grant(&state.pool, &grant_id)
        .await
        .expect("revoke");
    assert_eq!(
        gated_with_bearer(state, &doomed, ENV_HOST).await,
        StatusCode::FOUND
    );
    harness.finish().await;
}

/// Target-scoped entitlements pin the session flow to one preview: the
/// entitled host issues, the sibling 403s. A project entitlement covers
/// both siblings.
#[tokio::test]
async fn preview_target_scoped_entitlement_is_pinned() {
    let harness = Harness::new().await;
    let app = harness.seed_app("test").await;
    let _env = seed_environment(&harness, &app, "feat-x").await;
    let _other = seed_environment(&harness, &app, "other").await;
    let state = &harness.state;
    let target =
        crate::deployment_target::ensure_preview_target(&state.pool, &app.id, "refs/heads/feat-x")
            .await
            .expect("target")
            .id;
    let other_host = format!("other.{}.localhost", app.slug);
    let principal = seed_preview_principal(&harness, "scoped-viewer").await;
    grant_project_preview(&harness, &principal, &app.id, Some(&target)).await;
    let cookie = session_cookie_for(&harness, &principal).await;

    let resp = issue(&harness, ENV_HOST, "%2Fdash", Some(&cookie)).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let (status, _) = body_text(issue(&harness, &other_host, "%2Fdash", Some(&cookie)).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    harness.finish().await;
}

/// The code binds the target seen at mint: deleting and recreating the
/// target between issue and exchange (a retarget — a new row id) burns the
/// code instead of admitting against the new target.
#[tokio::test]
async fn preview_exchange_refuses_a_retargeted_preview() {
    let harness = Harness::new().await;
    let app = harness.seed_app("test").await;
    let _env = seed_environment(&harness, &app, "feat-x").await;
    let state = &harness.state;
    let target =
        crate::deployment_target::ensure_preview_target(&state.pool, &app.id, "refs/heads/feat-x")
            .await
            .expect("target")
            .id;
    let principal = seed_preview_principal(&harness, "viewer").await;
    grant_project_preview(&harness, &principal, &app.id, None).await;
    let cookie = session_cookie_for(&harness, &principal).await;

    let resp = issue(&harness, ENV_HOST, "%2Fdash", Some(&cookie)).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let code = code_from_location(&location(&resp));

    // Retarget: the row the code bound is gone, a fresh row serves the same
    // ref under a new id.
    crate::deployment_target::delete_target(&state.pool, &target)
        .await
        .expect("delete target");
    let fresh =
        crate::deployment_target::ensure_preview_target(&state.pool, &app.id, "refs/heads/feat-x")
            .await
            .expect("target")
            .id;
    assert_ne!(fresh, target, "recreated target has a new id");

    assert_eq!(
        exchange(&harness, ENV_HOST, &code).await.status(),
        StatusCode::NOT_FOUND
    );
    harness.finish().await;
}
