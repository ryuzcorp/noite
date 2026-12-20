//! Void access gate (`GET /v1/edge/void-access`, Caddy `forward_auth`).
//!
//! Every route carrying `void_access` in the edge table asks this endpoint
//! before proxying to the project fleet. The runner is the runtime authority
//! per request: it reads `project_protection` from SQLite on each request,
//! resolves the host-bound `__Host-noite_access` session through
//! `identity::edge`, and answers:
//!
//! - public project → `200` with no identity headers (Caddy proceeds, having
//!   already deleted any client-sent `void-access-*` headers);
//! - protected project, valid session → `200` with the dispatch
//!   `Void-Access-Project/Email/Name/Sub/Audience` headers that Caddy copies
//!   onto the Worker request;
//! - protected project, no session → `302` to
//!   `<identity origin>/edge/authorize?project=…&return_to=…&state=…` for a
//!   browser navigation (`Accept` contains `text/html` and not fetch/XHR),
//!   else `401` JSON;
//! - `/__noite/auth/callback` on a protected host → verifies the host-bound
//!   single-use state cookie, redeems the one-time code, checks allowed
//!   groups, creates the host-bound session cookie, and redirects to the
//!   stored same-host `return_to`;
//! - `/__noite/auth/logout` and `/cdn-cgi/access/logout` → revokes the
//!   session, clears the cookie, and redirects to `<identity origin>/logout`.
//!
//! Changing a project's protection never redeploys the Worker: the next
//! request sees the new `project_protection` row.

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};

use axum::{
    extract::{ConnectInfo, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use constant_time_eq::constant_time_eq;
use serde_json::json;
use sqlx::SqlitePool;

use crate::{
    authority,
    config::is_localhost_domain,
    identity::edge::{self as identity_edge, EdgeIdentity},
    void::protection::{self, ProjectProtection},
    AppState,
};

/// Host-only session cookie on the protected project host.
pub const SESSION_COOKIE: &str = "__Host-noite_access";
/// Short-lived host-only login state cookie set when sending a browser to
/// Noite ID's `/edge/authorize`.
pub const STATE_COOKIE: &str = "__Host-noite_access_state";
/// Session cookie lifetime mirrors the 30-day absolute session bound.
pub const SESSION_MAX_AGE_SECS: i64 = 30 * 24 * 3600;
/// State cookie lifetime (the identity hand-off code lives 60 s; 10 min
/// gives the visitor time to finish an interactive passkey sign-in).
pub const STATE_MAX_AGE_SECS: i64 = 10 * 60;

const CALLBACK_PATH: &str = "/__noite/auth/callback";
const LOGOUT_PATH: &str = "/__noite/auth/logout";
const CLOUDFLARE_LOGOUT_PATH: &str = "/cdn-cgi/access/logout";
/// Project id supplied by the edge from its route table (caddy forward_auth
/// `header_up`); the runner resolves the project from this header only.
const PROJECT_HEADER: &str = "x-noite-project";
/// Client IP supplied by Caddy's forward_auth `header_up` (overwriting any
/// client copy), used only to bound pending login states per client.
const CLIENT_IP_HEADER: &str = "x-noite-client-ip";

fn canonical_ip(ip: IpAddr) -> String {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => v6.to_string(),
        },
        IpAddr::V4(v4) => v4.to_string(),
    }
}

fn is_loopback_peer(peer: SocketAddr) -> bool {
    match peer.ip() {
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        IpAddr::V4(v4) => v4.is_loopback(),
    }
}

fn client_ip(headers: &HeaderMap, peer: SocketAddr) -> String {
    header_text(headers, CLIENT_IP_HEADER)
        .and_then(|value| value.parse::<IpAddr>().ok())
        .map(canonical_ip)
        .unwrap_or_else(|| canonical_ip(peer.ip()))
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::trim)
        .find(|value| !value.is_empty())
}

fn all_header_text(headers: &HeaderMap, name: &str) -> String {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect::<Vec<_>>()
        .join("; ")
}

fn original_host(headers: &HeaderMap) -> Option<&str> {
    header_text(headers, header::HOST.as_str()).or_else(|| header_text(headers, "x-forwarded-host"))
}

fn original_uri(headers: &HeaderMap) -> String {
    let raw = header_text(headers, "x-forwarded-uri").unwrap_or("/");
    // The URI is a path+query; never let a scheme-relative `//host` or a
    // missing slash escape the original host when building return_to.
    if raw.starts_with('/') && !raw.starts_with("//") && !raw.chars().any(char::is_control) {
        raw.to_string()
    } else {
        "/".to_string()
    }
}

fn original_scheme(headers: &HeaderMap, local: bool) -> &'static str {
    match header_text(headers, "x-forwarded-proto") {
        Some(value) if value.eq_ignore_ascii_case("https") => "https",
        Some(value) if value.eq_ignore_ascii_case("http") => "http",
        _ => {
            if local {
                "http"
            } else {
                "https"
            }
        }
    }
}

/// One cookie value from all Cookie headers (case-sensitive name match).
fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for raw in headers.get_all(header::COOKIE).iter() {
        let Ok(text) = raw.to_str() else {
            continue;
        };
        for pair in text.split(';') {
            let pair = pair.trim();
            let Some((key, value)) = pair.split_once('=') else {
                continue;
            };
            if key.trim() == name {
                let value = value.trim();
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}

/// One decoded query parameter from a request URI.
fn query_param(uri: &str, wanted: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(&format!("http://edge.invalid{uri}")).ok()?;
    parsed
        .query_pairs()
        .find(|(key, _)| key == wanted)
        .map(|(_, value)| value.into_owned())
}

/// The absolute original request URL, as an origin-validated `Url` on the
/// request's own host. `None` when the Host header is not a valid authority
/// or the path tries to change the origin.
fn request_url(headers: &HeaderMap, local: bool) -> Option<reqwest::Url> {
    let host = original_host(headers)?;
    if host
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | '@' | '#' | '?'))
    {
        return None;
    }
    let scheme = original_scheme(headers, local);
    let uri = original_uri(headers);
    let url = reqwest::Url::parse(&format!("{scheme}://{host}{uri}")).ok()?;
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return None;
    }
    Some(url)
}

fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Whether the request is a top-level browser navigation that should be
/// redirected to Noite ID. `Accept` must ask for HTML, and fetch/XHR
/// requests (`Sec-Fetch-Mode` other than `navigate`, `X-Requested-With`,
/// non-document `Sec-Fetch-Dest`) are refused with a 401 JSON instead.
fn is_browser_navigation(headers: &HeaderMap) -> bool {
    let accept = all_header_text(headers, header::ACCEPT.as_str()).to_ascii_lowercase();
    if !accept.contains("text/html") {
        return false;
    }
    if header_text(headers, "x-requested-with")
        .is_some_and(|value| value.eq_ignore_ascii_case("XMLHttpRequest"))
    {
        return false;
    }
    if let Some(mode) = header_text(headers, "sec-fetch-mode") {
        if !mode.eq_ignore_ascii_case("navigate") {
            return false;
        }
    }
    if let Some(dest) = header_text(headers, "sec-fetch-dest") {
        if !matches!(
            dest.to_ascii_lowercase().as_str(),
            "document" | "iframe" | "frame"
        ) {
            return false;
        }
    }
    true
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn iso_in(seconds: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::seconds(seconds))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn random_state() -> String {
    let bytes: [u8; 32] = rand::random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn no_store(response: &mut Response) {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
}

fn redirect(location: &str, cookies: &[String]) -> Response {
    let mut response = StatusCode::FOUND.into_response();
    let headers = response.headers_mut();
    match HeaderValue::from_str(location) {
        Ok(value) => {
            headers.insert(header::LOCATION, value);
        }
        Err(_) => return text_error(StatusCode::BAD_REQUEST, "invalid redirect target"),
    }
    for cookie in cookies {
        if let Ok(value) = HeaderValue::from_str(cookie) {
            headers.append(header::SET_COOKIE, value);
        }
    }
    no_store(&mut response);
    response
}

fn text_error(status: StatusCode, message: &str) -> Response {
    let mut response = (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        )],
        message.to_string(),
    )
        .into_response();
    no_store(&mut response);
    response
}

fn json_response(status: StatusCode, body: serde_json::Value) -> Response {
    let text = body.to_string();
    let mut response = (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        )],
        text,
    )
        .into_response();
    no_store(&mut response);
    response
}

fn group_denied_page() -> Response {
    let html = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
        <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
        <title>Access denied</title>\
        <style>body{margin:0;min-height:100vh;display:grid;place-items:center;\
        font-family:ui-sans-serif,system-ui,sans-serif;background:#0b0e14;color:#e6e9f0}\
        main{max-width:28rem;padding:2rem;border:1px solid #232838;border-radius:1rem;\
        background:#11151f}h1{margin-top:0;font-size:1.5rem}p{color:#9aa3b2}</style>\
        </head><body><main><h1>403 · Access denied</h1>\
        <p>You are signed in with Noite ID, but your account is not in a group \
        allowed to access this project.</p></main></body></html>";
    let mut response = (
        StatusCode::FORBIDDEN,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )],
        html.to_string(),
    )
        .into_response();
    no_store(&mut response);
    response
}

fn session_cookie(token: &str) -> String {
    format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age={SESSION_MAX_AGE_SECS}"
    )
}

fn state_cookie(state: &str) -> String {
    format!(
        "{STATE_COOKIE}={state}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age={STATE_MAX_AGE_SECS}"
    )
}

fn clear_cookie(name: &str) -> String {
    format!("{name}=; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=0")
}

/// Whether `identity` may enter a project with `settings.allowed_groups`.
/// Empty means every active Noite ID user. Entries match Noite ID group ids
/// only; group names are display labels and never authorize entry.
async fn identity_allowed(
    pool: &SqlitePool,
    identity: &EdgeIdentity,
    settings: &ProjectProtection,
) -> sqlx::Result<bool> {
    if settings.allowed_groups.is_empty() {
        return Ok(true);
    }
    let allowed: HashSet<&str> = settings.allowed_groups.iter().map(String::as_str).collect();
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT g.id FROM identity_group g \
         JOIN identity_group_member m ON m.group_id = g.id \
         WHERE m.user_id = ?",
    )
    .bind(&identity.user_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().any(|(id,)| allowed.contains(id.as_str())))
}

fn identity_ok(project_id: &str, identity: &EdgeIdentity) -> Response {
    let mut response = StatusCode::OK.into_response();
    let headers = response.headers_mut();
    let mut set = |name: &'static str, value: &str| -> bool {
        match HeaderValue::from_str(value) {
            Ok(value) => {
                headers.insert(name, value);
                true
            }
            Err(_) => false,
        }
    };
    if !set("void-access-project", project_id)
        || !set("void-access-sub", &identity.sub)
        || !set("void-access-audience", project_id)
    {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if identity.email_verified && !set("void-access-email", &identity.email) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if !identity.name.is_empty() {
        let encoded = percent_encode(&identity.name);
        if !set("void-access-name", &encoded) {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    no_store(&mut response);
    response
}

fn unauth_json() -> Response {
    json_response(
        StatusCode::UNAUTHORIZED,
        json!({
            "error": "authentication_required",
            "message": "Sign in with Noite ID to access this project.",
        }),
    )
}

async fn handle_callback(
    state: &AppState,
    app_id: &str,
    binding_host: &str,
    current_url: &reqwest::Url,
    headers: &HeaderMap,
    settings: &ProjectProtection,
    uri: &str,
) -> Response {
    let clear_state = clear_cookie(STATE_COOKIE);
    let Some(code) = query_param(uri, "code").filter(|v| !v.is_empty()) else {
        let mut response = text_error(StatusCode::BAD_REQUEST, "missing sign-in code");
        if let Ok(value) = HeaderValue::from_str(&clear_state) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
        return response;
    };
    let Some(state_param) = query_param(uri, "state").filter(|v| !v.is_empty()) else {
        let mut response = text_error(StatusCode::BAD_REQUEST, "missing sign-in state");
        if let Ok(value) = HeaderValue::from_str(&clear_state) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
        return response;
    };
    let Some(cookie_state) = cookie_value(headers, STATE_COOKIE) else {
        return text_error(StatusCode::BAD_REQUEST, "missing sign-in state cookie");
    };
    if !constant_time_eq(cookie_state.as_bytes(), state_param.as_bytes()) {
        return text_error(
            StatusCode::BAD_REQUEST,
            "sign-in state does not match this browser",
        );
    }
    let digest = authority::bearer_digest(&state_param);
    let stored_return_to =
        match protection::take_access_state(&state.pool, &digest, app_id, binding_host).await {
            Ok(value) => value,
            Err(error) => {
                tracing::error!(%error, "void access state lookup failed");
                return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
            }
        };
    let Some(return_to) = stored_return_to else {
        let mut response = text_error(StatusCode::BAD_REQUEST, "sign-in state expired or unknown");
        if let Ok(value) = HeaderValue::from_str(&clear_state) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
        return response;
    };
    let Ok(return_url) = reqwest::Url::parse(&return_to) else {
        return text_error(StatusCode::BAD_REQUEST, "invalid return target");
    };
    if !same_origin(&return_url, current_url) {
        return text_error(
            StatusCode::BAD_REQUEST,
            "return target does not belong to this host",
        );
    }
    let identity = match identity_edge::redeem_code(&state.pool, &code, app_id, binding_host).await
    {
        Ok(Some(identity)) => identity,
        Ok(None) => {
            return text_error(
                StatusCode::BAD_REQUEST,
                "sign-in code is invalid, expired, or for another host",
            )
        }
        Err(error) => {
            tracing::error!(%error, "void access code redemption failed");
            return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
        }
    };
    let allowed = match identity_allowed(&state.pool, &identity, settings).await {
        Ok(allowed) => allowed,
        Err(error) => {
            tracing::error!(%error, "void access group check failed");
            return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
        }
    };
    if !allowed {
        tracing::info!(
            project = app_id,
            user = %identity.user_id,
            "void access refused: user not in an allowed group"
        );
        let mut response = group_denied_page();
        if let Ok(value) = HeaderValue::from_str(&clear_state) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
        return response;
    }
    let token =
        match identity_edge::create_session(&state.pool, app_id, binding_host, &identity.user_id)
            .await
        {
            Ok(token) => token,
            Err(error) => {
                tracing::error!(%error, "void access session create failed");
                return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
            }
        };
    redirect(return_url.as_str(), &[session_cookie(&token), clear_state])
}

async fn handle_logout(state: &AppState, headers: &HeaderMap) -> Response {
    if let Some(token) = cookie_value(headers, SESSION_COOKIE) {
        if let Err(error) = identity_edge::revoke_session(&state.pool, &token).await {
            tracing::error!(%error, "void access session revoke failed");
            return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
        }
    }
    let mut target = reqwest::Url::parse(&state.config.public_identity_origin())
        .unwrap_or_else(|_| reqwest::Url::parse("http://localhost").expect("static url"));
    target.set_path("/logout");
    target.set_query(None);
    target.set_fragment(None);
    redirect(
        target.as_str(),
        &[clear_cookie(SESSION_COOKIE), clear_cookie(STATE_COOKIE)],
    )
}

/// `GET /v1/edge/void-access`: Caddy `forward_auth` for Void project hosts.
///
/// Only a loopback peer (Caddy's forward_auth on the same host) may call this:
/// the project header is trusted from Caddy only, and a public request must
/// never use this endpoint as a project-existence or protection oracle.
pub async fn void_access(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !is_loopback_peer(peer) {
        return text_error(StatusCode::FORBIDDEN, "loopback peer required");
    }
    let client_cap = state
        .config
        .edge_sees_clients()
        .then(|| client_ip(&headers, peer));
    let Some(host) = original_host(&headers).map(str::to_string) else {
        return text_error(StatusCode::BAD_REQUEST, "missing host");
    };
    let Some(project_id) = header_text(&headers, PROJECT_HEADER).map(str::to_string) else {
        return text_error(StatusCode::BAD_REQUEST, "missing project");
    };
    if project_id.len() > 128
        || project_id
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return text_error(StatusCode::BAD_REQUEST, "invalid project");
    }
    let app = match crate::db::get_app(&state.pool, &project_id).await {
        Ok(Some(app)) => app,
        Ok(None) => return text_error(StatusCode::NOT_FOUND, "project not found"),
        Err(error) => {
            tracing::error!(%error, "void access project lookup failed");
            return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
        }
    };
    let binding_host = identity_edge::normalize_host(&host);
    if binding_host.is_empty() {
        return text_error(StatusCode::BAD_REQUEST, "invalid host");
    }
    let settings = match protection::get(&state.pool, &app.id).await {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, "void access protection read failed");
            return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
        }
    };
    if !settings.protected {
        // Public project: no identity headers; Caddy proceeds to the fleet.
        let mut response = StatusCode::OK.into_response();
        no_store(&mut response);
        return response;
    }

    let local = is_localhost_domain(&state.config.base_domain);
    let Some(current_url) = request_url(&headers, local) else {
        return text_error(StatusCode::BAD_REQUEST, "invalid request host or path");
    };
    let uri = original_uri(&headers);
    let path = uri.split('?').next().unwrap_or("/");

    if path == CALLBACK_PATH {
        return handle_callback(
            &state,
            &app.id,
            &binding_host,
            &current_url,
            &headers,
            &settings,
            &uri,
        )
        .await;
    }
    if path == LOGOUT_PATH || path == CLOUDFLARE_LOGOUT_PATH {
        return handle_logout(&state, &headers).await;
    }

    if let Some(token) = cookie_value(&headers, SESSION_COOKIE) {
        match identity_edge::resolve_session(&state.pool, &token, &app.id, &binding_host).await {
            Ok(Some(identity)) => {
                let allowed = match identity_allowed(&state.pool, &identity, &settings).await {
                    Ok(allowed) => allowed,
                    Err(error) => {
                        tracing::error!(%error, "void access group check failed");
                        return text_error(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "authority unavailable",
                        );
                    }
                };
                if !allowed {
                    return group_denied_page();
                }
                return identity_ok(&app.id, &identity);
            }
            Ok(None) => {}
            Err(error) => {
                tracing::error!(%error, "void access session resolve failed");
                return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
            }
        }
    }

    if !is_browser_navigation(&headers) {
        return unauth_json();
    }
    if current_url.as_str().len() > 2048 {
        return text_error(
            StatusCode::BAD_REQUEST,
            "request URL is too long to return to",
        );
    }
    let state_token = random_state();
    let expires_at = iso_in(STATE_MAX_AGE_SECS);
    if let Err(error) = protection::put_access_state(
        &state.pool,
        &authority::bearer_digest(&state_token),
        &app.id,
        &binding_host,
        client_cap.as_deref(),
        current_url.as_str(),
        &expires_at,
    )
    .await
    {
        tracing::error!(%error, "void access state store failed");
        return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
    }
    let Ok(mut authorize) = reqwest::Url::parse(&format!(
        "{}/edge/authorize",
        state.config.public_identity_origin().trim_end_matches('/')
    )) else {
        return text_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "identity origin unavailable",
        );
    };
    authorize
        .query_pairs_mut()
        .append_pair("project", &app.id)
        .append_pair("return_to", current_url.as_str())
        .append_pair("state", &state_token);
    redirect(authorize.as_str(), &[state_cookie(&state_token)])
}
