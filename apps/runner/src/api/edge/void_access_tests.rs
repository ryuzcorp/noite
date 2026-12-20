use axum::{
    extract::{ConnectInfo, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::Response,
};
use std::net::SocketAddr;
use tower::ServiceExt;

use crate::{
    api::tests::Harness,
    authority,
    identity::{edge as identity_edge, store as identity_store},
    void::protection::{self, ProjectProtection},
};

use super::void_access::{void_access, SESSION_COOKIE, STATE_COOKIE};

const LOOPBACK_PEER: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 45000);

fn headers_for_host(host: &str, uri: &str, accept: &str, extra: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    map.insert(header::HOST, HeaderValue::from_str(host).unwrap());
    map.insert(
        HeaderName::from_static("x-forwarded-uri"),
        HeaderValue::from_str(uri).unwrap(),
    );
    map.insert(header::ACCEPT, HeaderValue::from_str(accept).unwrap());
    for (name, value) in extra {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(value).unwrap(),
        );
    }
    map
}

fn headers(slug: &str, uri: &str, accept: &str, extra: &[(&str, &str)]) -> HeaderMap {
    headers_for_host(&format!("{slug}.localhost:9080"), uri, accept, extra)
}

async fn call_from(h: &Harness, peer: SocketAddr, mut req: HeaderMap) -> Response {
    // Mirror Caddy forward_auth: the edge resolves the route's project id
    // from its table and passes it in X-Noite-Project. Tests keep the short
    // `headers(slug, ...)` helper by resolving the slug here.
    if !req.contains_key("x-noite-project") {
        if let Some(host) = req
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
        {
            let binding = host.split(':').next().unwrap_or(&host).to_ascii_lowercase();
            let app = match binding.strip_suffix(".localhost") {
                Some(slug) => crate::db::get_app_by_slug(&h.state.pool, slug)
                    .await
                    .unwrap_or(None),
                None => crate::db::get_app_by_domain(&h.state.pool, &binding)
                    .await
                    .unwrap_or(None),
            };
            if let Some(app) = app {
                req.insert(
                    HeaderName::from_static("x-noite-project"),
                    HeaderValue::from_str(&app.id).unwrap(),
                );
            }
        }
    }
    void_access(State(h.state.clone()), ConnectInfo(peer), req).await
}

async fn call(h: &Harness, req: HeaderMap) -> Response {
    call_from(h, LOOPBACK_PEER, req).await
}

async fn seed_preview_env(
    h: &Harness,
    app: &crate::models::App,
    label: &str,
    public: bool,
) -> crate::db::EnvironmentRoute {
    let id = format!("env-{label}-{}", crate::models::new_id());
    let now = crate::models::now_iso();
    let git_ref = format!("refs/heads/{label}");
    sqlx::query(
        "INSERT INTO environment (id, app_id, label, kind, git_ref, created_by, fleet_bucket, \
         listen_port, internal_port, status, desired_state, last_deployed_at, public, \
         created_at, updated_at) \
         VALUES (?, ?, ?, 'branch', ?, '', 'bucket', 20021, 20022, 'running', 'running', ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&app.id)
    .bind(label)
    .bind(&git_ref)
    .bind(&now)
    .bind(i64::from(public))
    .bind(&now)
    .bind(&now)
    .execute(&h.state.pool)
    .await
    .expect("seed preview environment");
    crate::db::environment_route(&h.state.pool, &app.slug, label)
        .await
        .expect("environment route")
        .expect("environment row")
}

/// Drive a browser through the full Noite ID edge sign-in for `host`,
/// including the real `/edge/authorize` handler, and return the host-bound
/// access session cookie value.
async fn preview_sign_in(
    h: &Harness,
    app: &crate::models::App,
    host: &str,
    identity_session: &str,
) -> String {
    let start = call(
        h,
        headers_for_host(
            host,
            "/portal?tab=1",
            "text/html,application/xhtml+xml",
            &[("x-noite-project", &app.id)],
        ),
    )
    .await;
    assert_eq!(start.status(), StatusCode::FOUND);
    let authorize_url = reqwest::Url::parse(
        start
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap(),
    )
    .expect("authorize url");
    assert_eq!(authorize_url.host_str(), Some("id.localhost"));
    let state_param = authorize_url
        .query_pairs()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned())
        .expect("state param");
    let state_value = set_cookie_values(start.headers())
        .iter()
        .find_map(|cookie| {
            let (name, value) = cookie_pair(cookie);
            (name == STATE_COOKIE).then_some(value)
        })
        .expect("state cookie");

    let authorize_uri = format!(
        "{}?{}",
        authorize_url.path(),
        authorize_url.query().unwrap_or("")
    );
    let authorize_req = axum::http::Request::builder()
        .method("GET")
        .uri(authorize_uri)
        .header("host", "id.localhost:9080")
        .header(
            "cookie",
            format!("{}={}", identity_store::SESSION_COOKIE, identity_session),
        )
        .body(axum::body::Body::empty())
        .expect("authorize request");
    let authorized = h
        .router
        .clone()
        .oneshot(authorize_req)
        .await
        .expect("authorize handler");
    assert_eq!(authorized.status(), StatusCode::FOUND);
    let callback_url = reqwest::Url::parse(
        authorized
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap(),
    )
    .expect("callback url");
    assert!(callback_url.path().starts_with("/__noite/auth/callback"));
    let callback_uri = format!(
        "{}?{}",
        callback_url.path(),
        callback_url.query().unwrap_or("")
    );
    let callback = call(
        h,
        headers_for_host(
            host,
            &callback_uri,
            "text/html",
            &[
                ("x-noite-project", &app.id),
                ("cookie", &format!("{STATE_COOKIE}={state_value}")),
            ],
        ),
    )
    .await;
    assert_eq!(callback.status(), StatusCode::FOUND);
    let location = callback
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(location, format!("http://{host}/portal?tab=1"));
    assert_eq!(
        callback_url
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.into_owned()),
        Some(state_param)
    );
    let session_cookie = set_cookie_values(callback.headers())
        .into_iter()
        .find(|cookie| cookie.starts_with(&format!("{SESSION_COOKIE}=")))
        .expect("access session cookie");
    cookie_pair(&session_cookie).1
}

async fn body_text(response: Response) -> (StatusCode, HeaderMap, String) {
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, headers, String::from_utf8_lossy(&bytes).to_string())
}

fn set_cookie_values(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(str::to_string)
        .collect()
}

fn cookie_pair(cookie: &str) -> (String, String) {
    let first = cookie.split(';').next().unwrap_or("");
    let (name, value) = first.split_once('=').unwrap_or((first, ""));
    (name.trim().to_string(), value.trim().to_string())
}

async fn protect(h: &Harness, app_id: &str, allowed: Vec<String>) -> ProjectProtection {
    protection::apply_schema(&h.state.pool)
        .await
        .expect("schema");
    let settings = ProjectProtection {
        protected: true,
        allowed_groups: allowed,
    };
    protection::set(&h.state.pool, app_id, &settings)
        .await
        .expect("protect");
    settings
}

async fn start_login(h: &Harness, slug: &str) -> (String, String) {
    let response = call(
        h,
        headers(
            slug,
            "/dashboard?x=1",
            "text/html,application/xhtml+xml",
            &[],
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    let location = response
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let url = reqwest::Url::parse(&location).expect("authorize url");
    let state_param = url
        .query_pairs()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned())
        .expect("state param");
    let cookies = set_cookie_values(response.headers());
    let state_cookie = cookies
        .iter()
        .find_map(|cookie| {
            let (name, value) = cookie_pair(cookie);
            (name == STATE_COOKIE).then_some((cookie.clone(), value))
        })
        .expect("state cookie set");
    assert!(
        state_cookie.0.contains("Path=/")
            && state_cookie.0.contains("HttpOnly")
            && state_cookie.0.contains("Secure")
            && state_cookie.0.contains("SameSite=Lax")
            && !state_cookie.0.contains("Domain="),
        "state cookie attrs: {}",
        state_cookie.0
    );
    (state_param, state_cookie.1)
}

#[tokio::test]
async fn public_project_allows_without_identity_headers() {
    let h = Harness::new().await;
    let app = h.seed_app("pubapp").await;
    protection::apply_schema(&h.state.pool).await.unwrap();
    let response = call(
        &h,
        headers(
            "pubapp",
            "/",
            "application/json",
            &[
                ("void-access-email", "forged@example.com"),
                ("cf-access-jwt-assertion", "forged-token"),
            ],
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    for name in [
        "void-access-project",
        "void-access-email",
        "void-access-sub",
        "void-access-name",
        "void-access-audience",
    ] {
        assert!(response.headers().get(name).is_none(), "{name} leaked");
    }
    assert!(protection::get(&h.state.pool, &app.id)
        .await
        .unwrap()
        .allowed_groups
        .is_empty());
    h.finish().await;
}

#[tokio::test]
async fn protected_project_redirects_browsers_and_401s_non_browsers() {
    let h = Harness::new().await;
    let app = h.seed_app("guardapp").await;
    protect(&h, &app.id, vec![]).await;

    let browser = call(
        &h,
        headers(
            "guardapp",
            "/dashboard?x=1",
            "text/html,application/xhtml+xml",
            &[],
        ),
    )
    .await;
    assert_eq!(browser.status(), StatusCode::FOUND);
    assert_eq!(
        browser.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    let location = browser
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        location.starts_with("http://id.localhost:9080/edge/authorize?"),
        "{location}"
    );
    let url = reqwest::Url::parse(location).unwrap();
    let params: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(
        params.get("project").map(String::as_str),
        Some(app.id.as_str())
    );
    assert_eq!(
        params.get("return_to").map(String::as_str),
        Some("http://guardapp.localhost:9080/dashboard?x=1")
    );
    assert!(params.get("state").is_some_and(|s| s.len() >= 32));
    let cookies = set_cookie_values(browser.headers());
    assert!(cookies
        .iter()
        .any(|c| c.starts_with(&format!("{STATE_COOKIE}="))));

    for req in [
        headers("guardapp", "/api/data", "application/json", &[]),
        headers(
            "guardapp",
            "/api/data",
            "text/html",
            &[("sec-fetch-mode", "cors")],
        ),
        headers(
            "guardapp",
            "/api/data",
            "text/html",
            &[("x-requested-with", "XMLHttpRequest")],
        ),
        headers(
            "guardapp",
            "/api/data",
            "text/html",
            &[("accept", "text/html"), ("sec-fetch-dest", "empty")],
        ),
    ] {
        let response = call(&h, req).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(response.headers().get(header::LOCATION).is_none());
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json; charset=utf-8"
        );
        assert!(set_cookie_values(response.headers()).is_empty());
        let (_, _, text) = body_text(response).await;
        assert!(text.contains("authentication_required"), "{text}");
    }
    h.finish().await;
}

#[tokio::test]
async fn unverified_email_is_not_injected() {
    let h = Harness::new().await;
    let app = h.seed_app("unverifiedapp").await;
    let user = identity_store::create_user(
        &h.state.pool,
        "pending@example.com",
        false,
        "pending",
        "Pending User",
    )
    .await
    .unwrap();
    protect(&h, &app.id, vec![]).await;
    let token =
        identity_edge::create_session(&h.state.pool, &app.id, "unverifiedapp.localhost", &user.id)
            .await
            .unwrap();
    let response = call(
        &h,
        headers(
            "unverifiedapp",
            "/",
            "application/json",
            &[("cookie", &format!("{SESSION_COOKIE}={token}"))],
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("void-access-project").unwrap(),
        app.id.as_str()
    );
    assert_eq!(
        response.headers().get("void-access-sub").unwrap(),
        user.id.as_str()
    );
    assert!(response.headers().get("void-access-email").is_none());
    h.finish().await;
}

#[tokio::test]
async fn callback_sets_host_only_session_cookie_and_identity_reaches_request() {
    let h = Harness::new().await;
    let app = h.seed_app("secureapp").await;
    let user = identity_store::create_user(
        &h.state.pool,
        "ada@example.com",
        true,
        "ada",
        "Ada Lovelace",
    )
    .await
    .unwrap();
    let group = identity_store::create_group(&h.state.pool, "engineering")
        .await
        .unwrap();
    identity_store::add_group_member(&h.state.pool, &group.id, &user.id)
        .await
        .unwrap();
    protect(&h, &app.id, vec![group.id.clone()]).await;

    let (state_param, state_value) = start_login(&h, "secureapp").await;
    let code =
        identity_edge::mint_edge_code(&h.state.pool, &user.id, &app.id, "secureapp.localhost")
            .await
            .unwrap();
    let callback_uri = format!("/__noite/auth/callback?code={code}&state={state_param}");
    let response = call(
        &h,
        headers(
            "secureapp",
            &callback_uri,
            "text/html",
            &[("cookie", &format!("{STATE_COOKIE}={state_value}"))],
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers().get(header::LOCATION).unwrap(),
        "http://secureapp.localhost:9080/dashboard?x=1"
    );
    let cookies = set_cookie_values(response.headers());
    assert_eq!(cookies.len(), 2, "{cookies:?}");
    let session_cookie = cookies
        .iter()
        .find(|c| c.starts_with(&format!("{SESSION_COOKIE}=")))
        .cloned()
        .expect("session cookie");
    assert!(
        session_cookie.contains("; Path=/; HttpOnly; Secure; SameSite=Lax")
            && !session_cookie.contains("Domain="),
        "session cookie attrs: {session_cookie}"
    );
    assert!(
        cookies
            .iter()
            .any(|c| c.starts_with(&format!("{STATE_COOKIE}=;")) && c.contains("Max-Age=0")),
        "state cookie cleared: {cookies:?}"
    );
    let (_, token) = cookie_pair(&session_cookie);
    assert!(!token.is_empty());

    // The same token cannot be replayed for the callback state, and the
    // cookie now authenticates ordinary requests with the identity headers.
    let replay = call(
        &h,
        headers(
            "secureapp",
            &callback_uri,
            "text/html",
            &[("cookie", &format!("{STATE_COOKIE}={state_value}"))],
        ),
    )
    .await;
    assert_eq!(replay.status(), StatusCode::BAD_REQUEST);

    let ok = call(
        &h,
        headers(
            "secureapp",
            "/account",
            "application/json",
            &[("cookie", &format!("{SESSION_COOKIE}={token}"))],
        ),
    )
    .await;
    assert_eq!(ok.status(), StatusCode::OK);
    let headers = ok.headers();
    assert_eq!(headers.get("void-access-project").unwrap(), app.id.as_str());
    assert_eq!(
        headers.get("void-access-audience").unwrap(),
        app.id.as_str()
    );
    assert_eq!(headers.get("void-access-email").unwrap(), "ada@example.com");
    assert_eq!(headers.get("void-access-sub").unwrap(), user.id.as_str());
    assert_eq!(headers.get("void-access-name").unwrap(), "Ada%20Lovelace");
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    h.finish().await;
}

#[tokio::test]
async fn callback_state_mismatch_and_foreign_return_to_are_rejected() {
    let h = Harness::new().await;
    let app = h.seed_app("mismatch").await;
    let user = identity_store::create_user(&h.state.pool, "bob@example.com", true, "bob", "Bob")
        .await
        .unwrap();
    protect(&h, &app.id, vec![]).await;
    let (state_param, _state_value) = start_login(&h, "mismatch").await;
    let code =
        identity_edge::mint_edge_code(&h.state.pool, &user.id, &app.id, "mismatch.localhost")
            .await
            .unwrap();

    // State cookie differs from the query state: refused before any code use.
    let mismatch = call(
        &h,
        headers(
            "mismatch",
            &format!("/__noite/auth/callback?code={code}&state={state_param}"),
            "text/html",
            &[("cookie", &format!("{STATE_COOKIE}=wrong-state"))],
        ),
    )
    .await;
    assert_eq!(mismatch.status(), StatusCode::BAD_REQUEST);
    let (_, _, text) = body_text(mismatch).await;
    assert!(text.contains("state"), "{text}");

    // A state row whose return_to points at a foreign host is refused even
    // with the matching state cookie.
    let foreign_state = "foreign-state-token";
    let foreign_code =
        identity_edge::mint_edge_code(&h.state.pool, &user.id, &app.id, "mismatch.localhost")
            .await
            .unwrap();
    protection::put_access_state(
        &h.state.pool,
        &authority::bearer_digest(foreign_state),
        &app.id,
        "mismatch.localhost",
        Some("203.0.113.5"),
        "http://evil.example/dashboard",
        &(chrono::Utc::now() + chrono::Duration::minutes(5))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    )
    .await
    .unwrap();
    let foreign = call(
        &h,
        headers(
            "mismatch",
            &format!("/__noite/auth/callback?code={foreign_code}&state={foreign_state}"),
            "text/html",
            &[("cookie", &format!("{STATE_COOKIE}={foreign_state}"))],
        ),
    )
    .await;
    assert_eq!(foreign.status(), StatusCode::BAD_REQUEST);
    let (_, _, text) = body_text(foreign).await;
    assert!(text.contains("host"), "{text}");
    h.finish().await;
}

#[tokio::test]
async fn group_denial_returns_403_page_on_callback_and_after_removal() {
    let h = Harness::new().await;
    let app = h.seed_app("gated").await;
    let user = identity_store::create_user(&h.state.pool, "eve@example.com", true, "eve", "Eve")
        .await
        .unwrap();
    let group = identity_store::create_group(&h.state.pool, "staff")
        .await
        .unwrap();
    protect(&h, &app.id, vec![group.id.clone()]).await;
    let (state_param, state_value) = start_login(&h, "gated").await;
    let code = identity_edge::mint_edge_code(&h.state.pool, &user.id, &app.id, "gated.localhost")
        .await
        .unwrap();
    let denied = call(
        &h,
        headers(
            "gated",
            &format!("/__noite/auth/callback?code={code}&state={state_param}"),
            "text/html",
            &[("cookie", &format!("{STATE_COOKIE}={state_value}"))],
        ),
    )
    .await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        denied.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/html; charset=utf-8"
    );
    let (_, _, html) = body_text(denied).await;
    assert!(html.contains("Access denied"), "{html}");

    // A live session loses access when the user's group membership goes.
    identity_store::add_group_member(&h.state.pool, &group.id, &user.id)
        .await
        .unwrap();
    let token = identity_edge::create_session(&h.state.pool, &app.id, "gated.localhost", &user.id)
        .await
        .unwrap();
    identity_store::remove_group_member(&h.state.pool, &group.id, &user.id)
        .await
        .unwrap();
    let revoked = call(
        &h,
        headers(
            "gated",
            "/private",
            "application/json",
            &[("cookie", &format!("{SESSION_COOKIE}={token}"))],
        ),
    )
    .await;
    assert_eq!(revoked.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        revoked.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/html; charset=utf-8"
    );
    h.finish().await;
}

#[tokio::test]
async fn allowed_groups_match_group_ids_not_names() {
    let h = Harness::new().await;
    let app = h.seed_app("namedgroups").await;
    let user = identity_store::create_user(&h.state.pool, "ida@example.com", true, "ida", "Ida")
        .await
        .unwrap();
    let group = identity_store::create_group(&h.state.pool, "staff")
        .await
        .unwrap();
    assert_ne!(group.id, "staff");
    identity_store::add_group_member(&h.state.pool, &group.id, &user.id)
        .await
        .unwrap();
    let token =
        identity_edge::create_session(&h.state.pool, &app.id, "namedgroups.localhost", &user.id)
            .await
            .unwrap();

    // The group's display name is not an authorization key.
    protect(&h, &app.id, vec!["staff".to_string()]).await;
    let denied = call(
        &h,
        headers(
            "namedgroups",
            "/",
            "application/json",
            &[("cookie", &format!("{SESSION_COOKIE}={token}"))],
        ),
    )
    .await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    protect(&h, &app.id, vec![group.id.clone()]).await;
    let allowed = call(
        &h,
        headers(
            "namedgroups",
            "/",
            "application/json",
            &[("cookie", &format!("{SESSION_COOKIE}={token}"))],
        ),
    )
    .await;
    assert_eq!(allowed.status(), StatusCode::OK);
    h.finish().await;
}

#[tokio::test]
async fn session_sliding_expiry_update_is_throttled() {
    let h = Harness::new().await;
    let user =
        identity_store::create_user(&h.state.pool, "slide@example.com", true, "slide", "Slide")
            .await
            .unwrap();
    let token = identity_edge::create_session(&h.state.pool, "proj-1", "app.localhost", &user.id)
        .await
        .unwrap();
    // Make the session look older than a minute, then resolve it once: the
    // slide must update last_seen_at and idle_expires_at.
    sqlx::query("UPDATE identity_edge_session SET last_seen_at = '2000-01-01T00:00:00.000Z'")
        .execute(&h.state.pool)
        .await
        .unwrap();
    identity_edge::resolve_session(&h.state.pool, &token, "proj-1", "app.localhost")
        .await
        .unwrap()
        .expect("session resolves");
    let (seen1, idle1): (String, String) =
        sqlx::query_as("SELECT last_seen_at, idle_expires_at FROM identity_edge_session LIMIT 1")
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
    assert_ne!(seen1, "2000-01-01T00:00:00.000Z");

    // A second resolve inside the minute must not write the row again.
    identity_edge::resolve_session(&h.state.pool, &token, "proj-1", "app.localhost")
        .await
        .unwrap()
        .expect("session resolves");
    let (seen2, idle2): (String, String) =
        sqlx::query_as("SELECT last_seen_at, idle_expires_at FROM identity_edge_session LIMIT 1")
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
    assert_eq!(seen2, seen1, "last_seen_at was written within the throttle");
    assert_eq!(
        idle2, idle1,
        "idle_expires_at was written within the throttle"
    );

    // After another minute, the slide resumes.
    sqlx::query("UPDATE identity_edge_session SET last_seen_at = '2000-01-01T00:00:00.000Z'")
        .execute(&h.state.pool)
        .await
        .unwrap();
    identity_edge::resolve_session(&h.state.pool, &token, "proj-1", "app.localhost")
        .await
        .unwrap()
        .expect("session resolves");
    let (seen3,): (String,) =
        sqlx::query_as("SELECT last_seen_at FROM identity_edge_session LIMIT 1")
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
    assert_ne!(seen3, "2000-01-01T00:00:00.000Z");
    h.finish().await;
}

#[tokio::test]
async fn logout_revokes_the_session_and_clears_cookies() {
    let h = Harness::new().await;
    let app = h.seed_app("byeapp").await;
    let user = identity_store::create_user(&h.state.pool, "eve@example.com", true, "eve", "Eve")
        .await
        .unwrap();
    protect(&h, &app.id, vec![]).await;
    let token = identity_edge::create_session(&h.state.pool, &app.id, "byeapp.localhost", &user.id)
        .await
        .unwrap();
    let logout = call(
        &h,
        headers(
            "byeapp",
            "/__noite/auth/logout",
            "text/html",
            &[("cookie", &format!("{SESSION_COOKIE}={token}"))],
        ),
    )
    .await;
    assert_eq!(logout.status(), StatusCode::FOUND);
    assert_eq!(
        logout.headers().get(header::LOCATION).unwrap(),
        "http://id.localhost:9080/logout"
    );
    let cookies = set_cookie_values(logout.headers());
    assert!(
        cookies
            .iter()
            .any(|c| c.starts_with(&format!("{SESSION_COOKIE}=;")) && c.contains("Max-Age=0")),
        "{cookies:?}"
    );
    assert!(
        cookies
            .iter()
            .any(|c| c.starts_with(&format!("{STATE_COOKIE}=;")) && c.contains("Max-Age=0")),
        "{cookies:?}"
    );

    // The revoked cookie is no longer a session: a browser is sent back to
    // sign in and an API client gets 401.
    let browser = call(
        &h,
        headers(
            "byeapp",
            "/",
            "text/html",
            &[("cookie", &format!("{SESSION_COOKIE}={token}"))],
        ),
    )
    .await;
    assert_eq!(browser.status(), StatusCode::FOUND);
    let api = call(
        &h,
        headers(
            "byeapp",
            "/api",
            "application/json",
            &[("cookie", &format!("{SESSION_COOKIE}={token}"))],
        ),
    )
    .await;
    assert_eq!(api.status(), StatusCode::UNAUTHORIZED);

    // The Cloudflare-compatible logout path behaves the same.
    let cf = call(
        &h,
        headers("byeapp", "/cdn-cgi/access/logout", "text/html", &[]),
    )
    .await;
    assert_eq!(cf.status(), StatusCode::FOUND);
    assert_eq!(
        cf.headers().get(header::LOCATION).unwrap(),
        "http://id.localhost:9080/logout"
    );
    h.finish().await;
}

#[tokio::test]
async fn project_resolution_uses_only_the_edge_project_header() {
    let h = Harness::new().await;
    let public_app = h.seed_app("publicapp").await;
    let protected_app = h.seed_app("protectedapp").await;
    protect(&h, &protected_app.id, vec![]).await;

    // The edge's route table decides the project: a stale Host pointing at a
    // public project must not bypass the protection of the route's project.
    let mut mismatch = headers("publicapp", "/", "application/json", &[]);
    mismatch.insert(
        HeaderName::from_static("x-noite-project"),
        HeaderValue::from_str(&protected_app.id).unwrap(),
    );
    assert_eq!(call(&h, mismatch).await.status(), StatusCode::UNAUTHORIZED);

    // A missing header is refused rather than falling back to a Host lookup.
    let bare = headers("publicapp", "/", "application/json", &[]);
    let missing = void_access(State(h.state.clone()), ConnectInfo(LOOPBACK_PEER), bare).await;
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);

    // Non-loopback peers are refused before the project lookup, so the
    // endpoint cannot be used as a project-existence/protection oracle.
    let forged = call_from(
        &h,
        SocketAddr::from(([203, 0, 113, 5], 12345)),
        headers("publicapp", "/", "application/json", &[]),
    )
    .await;
    assert_eq!(forged.status(), StatusCode::FORBIDDEN);

    // Unknown edge project ids are refused.
    let mut unknown = headers("publicapp", "/", "application/json", &[]);
    unknown.insert(
        HeaderName::from_static("x-noite-project"),
        HeaderValue::from_static("missing-project"),
    );
    assert_eq!(call(&h, unknown).await.status(), StatusCode::NOT_FOUND);
    assert!(!public_app.id.is_empty());
    h.finish().await;
}

#[tokio::test]
async fn project_host_resolution_covers_tenant_and_custom_domains() {
    let h = Harness::new().await;
    let app = h.seed_app("multihost").await;
    protect(&h, &app.id, vec![]).await;
    // A host with no known project has no edge route to pass.
    let unknown = call(&h, headers("someone-else", "/", "application/json", &[])).await;
    assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);

    // A verified custom domain resolves the same project.
    sqlx::query(
        "INSERT INTO app_domain (app_id, hostname, status, token, verified_at, created_at) \
         VALUES (?, ?, 'verified', 't', ?, ?)",
    )
    .bind(&app.id)
    .bind("app.example.test")
    .bind(crate::models::now_iso())
    .bind(crate::models::now_iso())
    .execute(&h.state.pool)
    .await
    .unwrap();
    let mut custom = HeaderMap::new();
    custom.insert(header::HOST, HeaderValue::from_static("app.example.test"));
    custom.insert(
        HeaderName::from_static("x-forwarded-uri"),
        HeaderValue::from_static("/"),
    );
    custom.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    let response = call(&h, custom).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    h.finish().await;
}

#[tokio::test]
async fn route_is_public_for_caddy_forward_auth() {
    let h = Harness::new().await;
    let app = h.seed_app("routeapp").await;
    let response = h
        .router
        .clone()
        .oneshot({
            let mut request = axum::http::Request::builder()
                .method("GET")
                .uri("/v1/edge/void-access")
                .header("host", "routeapp.localhost:9080")
                .header("x-noite-project", &app.id)
                .header("x-forwarded-uri", "/")
                .header("accept", "application/json")
                .body(axum::body::Body::empty())
                .unwrap();
            request
                .extensions_mut()
                .insert(axum::extract::connect_info::MockConnectInfo(LOOPBACK_PEER));
            request
        })
        .await
        .expect("router");
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn protected_project_preview_hosts_sign_in_through_noite_id() {
    let h = Harness::new().await;
    let app = h.seed_app("previewapp").await;
    protect(&h, &app.id, vec![]).await;
    let _env = seed_preview_env(&h, &app, "feat", true).await;
    let user = identity_store::create_user(
        &h.state.pool,
        "ada@example.com",
        true,
        "ada",
        "Ada Lovelace",
    )
    .await
    .unwrap();
    let identity_session = {
        let mut conn = h.state.pool.acquire().await.unwrap();
        let (_, token) =
            identity_store::create_session(&mut conn, &user.id, identity_store::AUTH_PASSKEY)
                .await
                .unwrap();
        identity_store::save_edge_consent(&mut conn, &user.id, &app.id, "previewapp.localhost")
            .await
            .unwrap();
        token
    };
    let flat = crate::edge::preview_auth::flat_preview_hostname(
        &app.slug,
        &app.id,
        "refs/heads/feat",
        "localhost",
    );
    for host in [
        "feat.previewapp.localhost:9080".to_string(),
        format!("{flat}:9080"),
    ] {
        let access = preview_sign_in(&h, &app, &host, &identity_session).await;
        let ok = call(
            &h,
            headers_for_host(
                &host,
                "/portal?tab=1",
                "text/html",
                &[
                    ("x-noite-project", &app.id),
                    ("cookie", &format!("{SESSION_COOKIE}={access}")),
                ],
            ),
        )
        .await;
        assert_eq!(ok.status(), StatusCode::OK, "host {host}");
        let headers = ok.headers();
        assert_eq!(headers.get("void-access-project").unwrap(), app.id.as_str());
        assert_eq!(
            headers.get("void-access-audience").unwrap(),
            app.id.as_str()
        );
        assert_eq!(headers.get("void-access-email").unwrap(), "ada@example.com");
        assert_eq!(headers.get("void-access-sub").unwrap(), user.id.as_str());
        assert_eq!(headers.get("void-access-name").unwrap(), "Ada%20Lovelace");
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    }
    h.finish().await;
}

#[tokio::test]
async fn members_only_preview_of_protected_project_requires_both_gates() {
    let h = Harness::new().await;
    let app = h.seed_app("membersapp").await;
    protect(&h, &app.id, vec![]).await;
    let env = seed_preview_env(&h, &app, "secret", false).await;
    let user = identity_store::create_user(
        &h.state.pool,
        "ada@example.com",
        true,
        "ada",
        "Ada Lovelace",
    )
    .await
    .unwrap();
    let identity_session = {
        let mut conn = h.state.pool.acquire().await.unwrap();
        let (_, token) =
            identity_store::create_session(&mut conn, &user.id, identity_store::AUTH_PASSKEY)
                .await
                .unwrap();
        identity_store::save_edge_consent(&mut conn, &user.id, &app.id, "membersapp.localhost")
            .await
            .unwrap();
        token
    };
    let host = "secret.membersapp.localhost:9080";
    let access = preview_sign_in(&h, &app, host, &identity_session).await;

    // Noite ID passes the Void access gate, but the members-only env gate
    // still challenges for its own preview session.
    let with_access = headers_for_host(
        host,
        "/secret",
        "text/html",
        &[
            ("x-noite-project", &app.id),
            ("cookie", &format!("{SESSION_COOKIE}={access}")),
        ],
    );
    let void_ok = call(&h, with_access.clone()).await;
    assert_eq!(void_ok.status(), StatusCode::OK);
    assert_eq!(
        void_ok.headers().get("void-access-email").unwrap(),
        "ada@example.com"
    );
    let gate = crate::edge::env_gate::env_gate(State(h.state.clone()), with_access).await;
    assert_eq!(gate.status(), StatusCode::FOUND);
    let expected_prefix = format!(
        "{}{}",
        h.state.config.public_api_origin(),
        crate::edge::preview_auth::PREVIEW_AUTH_PATH
    );
    assert!(
        gate.headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with(&expected_prefix),
        "{:?}",
        gate.headers().get(header::LOCATION)
    );

    // The env-gate cookie alone admits the environment gate but not Void
    // access on the protected project.
    let env_cookie = format!(
        "{}={}",
        crate::edge::env_gate::COOKIE_NAME,
        crate::edge::env_gate::mint_cookie(&h.state.config, &env.id)
    );
    let gate_only = headers_for_host(
        host,
        "/secret",
        "text/html",
        &[("x-noite-project", &app.id), ("cookie", &env_cookie)],
    );
    let gate_ok = crate::edge::env_gate::env_gate(State(h.state.clone()), gate_only.clone()).await;
    assert_eq!(gate_ok.status(), StatusCode::OK);
    let void_redirect = call(&h, gate_only).await;
    assert_eq!(void_redirect.status(), StatusCode::FOUND);
    assert!(void_redirect
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("http://id.localhost:9080/edge/authorize?"));

    // Both cookies: both gates pass and the Worker receives the identity.
    let both = headers_for_host(
        host,
        "/secret",
        "text/html",
        &[
            ("x-noite-project", &app.id),
            (
                "cookie",
                &format!("{SESSION_COOKIE}={access}; {env_cookie}"),
            ),
        ],
    );
    let void_both = call(&h, both.clone()).await;
    assert_eq!(void_both.status(), StatusCode::OK);
    assert_eq!(
        void_both.headers().get("void-access-email").unwrap(),
        "ada@example.com"
    );
    let gate_both = crate::edge::env_gate::env_gate(State(h.state.clone()), both).await;
    assert_eq!(gate_both.status(), StatusCode::OK);
    h.finish().await;
}

#[tokio::test]
async fn pending_client_cap_is_skipped_when_edge_cannot_see_clients() {
    let h = Harness::with_config(|cfg| {
        cfg.base_domain = "example.test".into();
        cfg.auto_https = false;
        cfg.tunnel_ingress = false;
        cfg.external_ingress = false;
        cfg.edge.trusted_proxies = crate::config::TrustedProxies {
            cloudflare: false,
            ranges: Vec::new(),
        };
    })
    .await;
    assert!(!h.state.config.edge_sees_clients());
    let app = h.seed_app("invisibleclients").await;
    protect(&h, &app.id, vec![]).await;
    let host = "invisibleclients.example.test";
    let total = protection::MAX_PENDING_STATES_PER_CLIENT + 3;
    for i in 0..total {
        let response = call(
            &h,
            headers_for_host(
                host,
                &format!("/login-step-{i}"),
                "text/html",
                &[
                    ("x-noite-project", &app.id),
                    ("x-noite-client-ip", "203.0.113.9"),
                ],
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FOUND);
    }
    let (count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM project_access_state WHERE host = ?")
            .bind(host)
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
    assert_eq!(
        count, total,
        "without client visibility the per-host cap is the only pending bound"
    );
    h.finish().await;
}
