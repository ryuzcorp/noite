//! Human operator authentication: Noite ID sign-in hand-off, runner
//! sessions, and operator invitations (stack spec §4.4).
//!
//! Humans do not hold passkeys or credentials on the runner. Any flow on
//! `api.<base>` that needs a signed-in human redirects to
//! `https://id.<base>/operator/authorize`; Noite ID authenticates the user,
//! checks the link to an enabled operator principal, and redirects back to
//! `/auth/callback` with a single-use 60 s code bound to this API origin.
//! Redeeming the code issues the existing `__Host-noite_session` cookie.
//! Authorization stays on the principal: grants, entitlements and scopes.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    extract::{ConnectInfo, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::authority::operator::{
    NewInvitation, HANDOFF_COOKIE_PREFIX, INVITATION_TTL_SECS, STATE_TTL_SECS,
};
use crate::authority::{
    self, held_access, write_audit, Access, AuditEntry, Resource, Scope, SESSION_ABSOLUTE_SECS,
    SESSION_COOKIE,
};
use crate::service::limits::KeyRateLimiter;
use crate::AppState;

/// Largest auth router body accepted: invite requests and logout JSON.
pub(crate) const AUTH_BODY_MAX: usize = 16 * 1024;

/// What `public_router`/`session_router` install for per-IP budgets. Built
/// per router from `Config::auth_rate_per_min`.
pub(crate) type AuthLimits = Arc<KeyRateLimiter>;

pub(crate) fn limits_for(state: &AppState) -> AuthLimits {
    Arc::new(KeyRateLimiter::with_budget(
        state.config.auth_rate_per_min,
        Duration::from_secs(60),
    ))
}

/// `GET /auth/*` browser routes (public). Parent mounts this outside the
/// bearer/grant middlewares.
pub(crate) fn public_router(limits: AuthLimits) -> Router<AppState> {
    Router::new()
        .route("/auth/signin", get(signin))
        .route("/auth/account", get(account_page))
        .route("/auth/callback", get(callback))
        .layer(Extension(limits))
}

/// Session-authorized `/auth` endpoints. Parent mounts this outside the
/// bearer/grant middlewares, behind [`require_session`].
pub(crate) fn session_router(state: &AppState, limits: AuthLimits) -> Router<AppState> {
    Router::new()
        .route("/auth/me", get(me))
        .route("/auth/logout", post(logout))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_session,
        ))
        .layer(Extension(limits))
}

/// Bearer-authorized invite management (`instance:admin`). Parent mounts this
/// inside the scoped-grant middleware, where `Extension<Access>` is present.
pub(crate) fn authenticated_router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route("/invites", post(create_invite).get(list_invites))
        .farol_route("/invites/{id}", delete(revoke_invite))
}

/// OpenAPI surface of this module (bearer routes carry the shared `grant`
/// scheme).
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(create_invite, list_invites, revoke_invite),
    components(schemas(
        InviteRequest,
        InviteResponse,
        InviteSummary,
        InviteResource,
        RevokedResponse,
        AuthError
    ))
)]
pub(super) struct AuthApi;

// ---------------------------------------------------------------------------
// Shared plumbing
// ---------------------------------------------------------------------------

/// Fixed-shape error body: machine word plus a generic description. Secrets
/// never appear here (or in the logs below: see `deny`).
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub(crate) struct AuthError {
    error: &'static str,
    error_description: &'static str,
}

pub(crate) fn deny(
    status: StatusCode,
    error: &'static str,
    description: &'static str,
    retry_after_secs: Option<u64>,
) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(secs) = retry_after_secs {
        headers.insert(
            header::RETRY_AFTER,
            HeaderValue::from_str(&secs.max(1).to_string())
                .unwrap_or(HeaderValue::from_static("60")),
        );
    }
    (
        status,
        headers,
        Json(AuthError {
            error,
            error_description: description,
        }),
    )
        .into_response()
}

/// `Cache-Control: no-store` on a success response carrying (or following) a
/// secret or a session cookie.
pub(crate) fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

pub(crate) fn db_unavailable() -> Response {
    deny(
        StatusCode::SERVICE_UNAVAILABLE,
        "authority_unavailable",
        "Runner authority unavailable",
        None,
    )
}

/// The direct TCP peer as an axum extractor. `ConnectInfo` is only present
/// when the server provides it (`into_make_service_with_connect_info` in
/// production); router unit tests driving handlers via `oneshot` carry
/// none, which reads as `None` — a header-only signal, never loopback.
/// (axum 0.8 has no `Option<T>` extractor, so this one-word wrapper
/// carries the optionality with an infallible rejection.)
pub(crate) struct PeerIp(pub Option<SocketAddr>);

impl<S> axum::extract::FromRequestParts<S> for PeerIp
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(PeerIp(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0),
        ))
    }
}

pub(crate) fn client_ip(headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
    // Caddy overwrites `X-Noite-Client-Ip` from its own `{client_ip}` — but
    // only a loopback peer is Caddy itself (or a direct loopback hit, which
    // carries no header). Any other peer is a client talking to the runner
    // directly, so its own address is the only key it cannot lie about.
    // `X-Forwarded-For` is never read here: its leftmost entry is
    // attacker-controlled. With no peer (router unit tests driving
    // handlers via `oneshot`), the header is the only client signal.
    fn header_key(headers: &HeaderMap) -> String {
        headers
            .get("x-noite-client-ip")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| crate::api::void_platform::auth::is_visitor_ip(s))
            .map(str::to_string)
            .unwrap_or_else(|| "direct".to_string())
    }
    match peer {
        Some(addr) if addr.ip().to_canonical().is_loopback() => header_key(headers),
        Some(addr) => addr.ip().to_canonical().to_string(),
        None => header_key(headers),
    }
}

pub(crate) async fn limited(limits: &AuthLimits, key: &str) -> Option<Response> {
    match limits.decision(&format!("auth:{key}"), Instant::now()) {
        Ok(_) => None,
        Err(retry_after) => Some(deny(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "Too many attempts; slow down and retry",
            Some(retry_after.as_secs()),
        )),
    }
}

pub(crate) fn session_token_from(headers: &HeaderMap) -> Option<String> {
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    cookie.split(';').find_map(|part| {
        part.trim()
            .strip_prefix(&format!("{SESSION_COOKIE}="))
            .map(str::to_string)
    })
}

fn set_cookie_headers(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let value = format!(
        "{SESSION_COOKIE}={token}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={SESSION_ABSOLUTE_SECS}"
    );
    headers.insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&value).expect("session token is hex"),
    );
    headers
}

fn clear_cookie_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "__Host-noite_session=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
        ),
    );
    headers
}

fn handoff_nonce_from(headers: &HeaderMap, sid: &str) -> Option<String> {
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    let name = format!("{HANDOFF_COOKIE_PREFIX}{sid}=");
    cookie.split(';').find_map(|part| {
        part.trim()
            .strip_prefix(&name)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

fn set_handoff_cookie_headers(sid: &str, nonce: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let value = format!(
        "{HANDOFF_COOKIE_PREFIX}{sid}={nonce}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={STATE_TTL_SECS}"
    );
    headers.insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&value).expect("handoff nonce is url-safe"),
    );
    headers
}

fn clear_handoff_cookie_header(sid: &str) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{HANDOFF_COOKIE_PREFIX}{sid}=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT"
    ))
    .expect("handoff sid is hex")
}

/// Mutating session endpoints require proof the call came from our own page:
/// an exact `Origin`, or a `Referer` under the API origin. Anything else —
/// including no header at all — is refused.
pub(crate) fn same_origin(state: &AppState, headers: &HeaderMap) -> bool {
    let origin = state.config.public_api_origin();
    if let Some(request_origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        return request_origin == origin;
    }
    if let Some(referer) = headers.get(header::REFERER).and_then(|v| v.to_str().ok()) {
        return referer == origin || referer.starts_with(&format!("{origin}/"));
    }
    false
}

/// Session middleware: resolves `__Host-noite_session` to an identified
/// principal. Unknown, revoked, expired, and disabled-principal sessions all
/// read as `401 no_session` — a session failure is never distinguished from
/// a missing one.
#[derive(Debug, Clone)]
pub(crate) struct SessionAccess {
    pub session_id: String,
    pub principal_id: String,
    pub principal_kind: String,
    pub principal_display: String,
    /// Last passkey assertion time (Unix milliseconds) carried from the
    /// Noite ID hand-off.
    pub auth_time: i64,
}

pub(crate) async fn require_session(
    State(state): State<AppState>,
    mut req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    match session_token_from(req.headers()) {
        Some(token) => match authority::load_session(&state.pool, &token).await {
            Ok(Some(info)) => {
                req.extensions_mut().insert(SessionAccess {
                    session_id: info.session_id,
                    principal_id: info.principal_id,
                    principal_kind: info.principal_kind,
                    principal_display: info.principal_display,
                    auth_time: info.auth_time,
                });
                no_store(next.run(req).await)
            }
            Ok(None) => deny(
                StatusCode::UNAUTHORIZED,
                "no_session",
                "No live session; sign in with Noite ID",
                None,
            ),
            Err(e) => {
                tracing::error!(error = format!("{e:#}"), "auth session lookup unavailable");
                db_unavailable()
            }
        },
        None => deny(
            StatusCode::UNAUTHORIZED,
            "no_session",
            "No live session; sign in with Noite ID",
            None,
        ),
    }
}

/// Strict scope parsing: unknown names refuse the whole request (never
/// defaulted, never filtered).
pub(crate) fn parse_scope_list(names: &[String]) -> Result<Vec<Scope>, ()> {
    names.iter().map(|n| Scope::parse(n).ok_or(())).collect()
}

/// Strict resource parsing: the type dictates which ids must be present.
pub(crate) fn resource_from_wire(
    resource_type: &str,
    project_id: Option<String>,
    target_id: Option<String>,
) -> Option<Resource> {
    match resource_type {
        "instance" if project_id.is_none() && target_id.is_none() => Some(Resource::Instance),
        "project" => match (project_id, target_id) {
            (Some(project_id), None) if !project_id.is_empty() => {
                Some(Resource::Project { project_id })
            }
            _ => None,
        },
        "target" => match (project_id, target_id) {
            (Some(project_id), Some(target_id))
                if !project_id.is_empty() && !target_id.is_empty() =>
            {
                Some(Resource::Target {
                    project_id,
                    target_id,
                })
            }
            _ => None,
        },
        _ => None,
    }
}

fn resource_wire(resource: &Resource) -> serde_json::Value {
    let (resource_type, project_id, target_id) = resource.parts();
    serde_json::json!({
        "type": resource_type,
        "project_id": project_id,
        "target_id": target_id,
    })
}

// ---------------------------------------------------------------------------
// Noite ID sign-in hand-off
// ---------------------------------------------------------------------------

/// Server-side `next` sanitizer for API-relative return paths: only a rooted
/// path on this origin is kept; anything else falls back to `/auth/account`.
fn sanitize_return_path(raw: Option<&str>) -> String {
    const DEFAULT: &str = "/auth/account";
    let Some(raw) = raw.filter(|s| !s.is_empty() && s.len() <= 2048) else {
        return DEFAULT.to_string();
    };
    let lower = raw.to_ascii_lowercase();
    if !raw.starts_with('/')
        || raw.starts_with("//")
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
        || lower.contains("%09")
        || lower.contains("%0a")
        || lower.contains("%0d")
        || lower.contains("%5c")
    {
        return DEFAULT.to_string();
    }
    let joined = format!("http://api.invalid{raw}");
    match reqwest::Url::parse(&joined) {
        Ok(url)
            if url.host_str() == Some("api.invalid")
                && url.username().is_empty()
                && url.password().is_none() =>
        {
            let mut out = url.path().to_string();
            if let Some(q) = url.query() {
                out.push('?');
                out.push_str(q);
            }
            if let Some(f) = url.fragment() {
                out.push('#');
                out.push_str(f);
            }
            if !out.starts_with('/') || out.starts_with("//") {
                return DEFAULT.to_string();
            }
            if out == "/auth/signin"
                || out.starts_with("/auth/signin?")
                || out.starts_with("/auth/callback")
            {
                return DEFAULT.to_string();
            }
            out
        }
        _ => DEFAULT.to_string(),
    }
}

/// Start the operator sign-in hand-off: mint a stateless HMAC-signed state
/// bound to this API origin and a per-flow browser nonce cookie, then
/// redirect the browser to Noite ID's `/operator/authorize`. Covers
/// `/auth/signin`, OAuth authorize/consent, the CLI login page and
/// invitations.
pub(crate) async fn start_operator_handoff(
    state: &AppState,
    raw_return_to: &str,
    flow: &str,
    max_age: Option<u64>,
) -> Response {
    let return_to = format!(
        "{}{}",
        state.config.public_api_origin(),
        sanitize_return_path(Some(raw_return_to))
    );
    let master = match state.config.require_master_key() {
        Ok(master) => master,
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "operator handoff master key unavailable"
            );
            return db_unavailable();
        }
    };
    let (state_token, nonce, sid) =
        match authority::operator::create_handoff_state(master, flow, &return_to, max_age) {
            Ok(triple) => triple,
            Err(e) => {
                tracing::error!(
                    error = format!("{e:#}"),
                    "operator handoff state unavailable"
                );
                return db_unavailable();
            }
        };
    let Ok(mut url) = reqwest::Url::parse(&state.config.public_identity_origin()) else {
        return db_unavailable();
    };
    url.set_path("/operator/authorize");
    url.query_pairs_mut()
        .append_pair("return_to", &return_to)
        .append_pair("state", &state_token);
    let mut res = (StatusCode::FOUND, [(header::LOCATION, url.to_string())]).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res.headers_mut()
        .extend(set_handoff_cookie_headers(&sid, &nonce));
    res
}

async fn signin(
    State(state): State<AppState>,
    Extension(limits): Extension<AuthLimits>,
    PeerIp(peer): PeerIp,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(res) = limited(&limits, &client_ip(&headers, peer)).await {
        return res;
    }
    let next = q.get("next").map(String::as_str).unwrap_or("/auth/account");
    start_operator_handoff(&state, next, "signin", None).await
}

async fn callback(
    State(state): State<AppState>,
    Extension(limits): Extension<AuthLimits>,
    PeerIp(peer): PeerIp,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Some(res) = limited(&limits, &client_ip(&headers, peer)).await {
        return res;
    }
    let code = q.get("code").map(String::as_str).unwrap_or_default();
    let expected_state = q.get("state").map(String::as_str).unwrap_or_default();
    if code.is_empty() || expected_state.is_empty() {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_handoff",
            "The sign-in hand-off is invalid or expired; start again",
            None,
        );
    }
    let master = match state.config.require_master_key() {
        Ok(master) => master,
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "operator handoff master key unavailable"
            );
            return db_unavailable();
        }
    };
    let Some(verified_state) = authority::operator::verify_handoff_state(master, expected_state)
    else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_handoff",
            "The sign-in hand-off is invalid or expired; start again",
            None,
        );
    };
    let Some(nonce) = handoff_nonce_from(&headers, &verified_state.sid) else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_handoff",
            "The sign-in hand-off is not bound to this browser; start again",
            None,
        );
    };
    let previous = session_token_from(&headers);
    let origin = state.config.public_api_origin();
    match authority::operator::redeem_handoff(
        &state.pool,
        code,
        &verified_state,
        &origin,
        &nonce,
        previous.as_deref(),
    )
    .await
    {
        Ok(Some(redeemed)) => {
            state.state_sync.mark_dirty();
            let mut res =
                (StatusCode::FOUND, [(header::LOCATION, redeemed.return_to)]).into_response();
            res.headers_mut()
                .extend(set_cookie_headers(&redeemed.session_token));
            res.headers_mut().append(
                header::SET_COOKIE,
                clear_handoff_cookie_header(&verified_state.sid),
            );
            no_store(res)
        }
        Ok(None) => deny(
            StatusCode::BAD_REQUEST,
            "invalid_handoff",
            "The sign-in hand-off is invalid, expired, or already used; start again",
            None,
        ),
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "operator handoff redeem unavailable"
            );
            db_unavailable()
        }
    }
}

// ---------------------------------------------------------------------------
// Pages (`/auth/account`) and session endpoints
// ---------------------------------------------------------------------------

const SHARED_CSS: &str = "body{font-family:system-ui,sans-serif;max-width:34rem;margin:4rem auto;padding:0 1rem;line-height:1.5}button{font-size:1rem;padding:.5rem 1rem;cursor:pointer;margin:.25rem}.meta{color:#555;font-size:.85rem}";

const PAGE_JS_HELPERS: &str = "const $=id=>document.getElementById(id);";

fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// [`page`] with an extra `form-action` source (the validated OAuth consent
/// redirect origin; Chromium enforces `form-action` on the 302 hop too).
pub(crate) fn page_with_form_action(
    title: &str,
    heading: &str,
    body: &str,
    script: &str,
    extra: &str,
) -> Response {
    use base64::Engine as _;
    let nonce = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8; 16]>());
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
        <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
        <title>{title} · Noite</title>\
        <style nonce=\"{nonce}\">{css}</style></head>\
        <body><main><h1>{heading}</h1>{body}<p id=\"err\" class=\"err\"></p></main>\
        <script nonce=\"{nonce}\" type=\"module\">{helpers}{script}</script></body></html>",
        title = escape_html(title),
        heading = escape_html(heading),
        nonce = nonce,
        css = SHARED_CSS,
        body = body,
        helpers = PAGE_JS_HELPERS,
        script = script,
    );
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "same-origin"),
            (
                header::CONTENT_SECURITY_POLICY,
                &format!(
                    "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; \
                     img-src 'none'; font-src 'none'; connect-src 'self'; \
                     frame-ancestors 'none'; base-uri 'none'; form-action 'self' {extra}"
                ),
            ),
        ],
        Html(html),
    )
        .into_response()
}

pub(crate) fn page(title: &str, heading: &str, body: &str, script: &str) -> Response {
    page_with_form_action(title, heading, body, script, "")
}

const ACCOUNT_JS: &str = r#"
const idLogout = $('id-logout').href;
async function clearSession() {
  try {
    await fetch('/auth/logout', { method: 'POST', headers: { 'content-type': 'application/json' }, body: '{}' });
  } catch (_) {}
}
$('logout').addEventListener('click', async () => {
  await clearSession();
  $('signed-in').hidden = true;
  $('signed-out').hidden = false;
});
$('logout-id').addEventListener('click', async () => {
  await clearSession();
  location.href = idLogout;
});
"#;

async fn account_page(
    State(state): State<AppState>,
    Extension(limits): Extension<AuthLimits>,
    PeerIp(peer): PeerIp,
    headers: HeaderMap,
) -> Response {
    if let Some(res) = limited(&limits, &client_ip(&headers, peer)).await {
        return res;
    }
    let session = match session_token_from(&headers) {
        Some(token) => match authority::load_session(&state.pool, &token).await {
            Ok(session) => session,
            Err(e) => {
                tracing::error!(error = format!("{e:#}"), "auth session lookup unavailable");
                return db_unavailable();
            }
        },
        None => None,
    };
    let Some(session) = session else {
        return start_operator_handoff(&state, "/auth/account", "account", None).await;
    };
    let id_logout = format!("{}/logout", state.config.public_identity_origin());
    let body = format!(
        "<div id=\"signed-in\">\
         <p id=\"who\">Signed in as <b>{display}</b> ({kind}).</p>\
         <button id=\"logout\">Sign out</button>\
         <button id=\"logout-id\">Sign out of Noite ID</button>\
         <p class=\"meta\">Operator sessions live on this API and expire after 7 days; \
         Noite ID is the identity provider.</p>\
         </div>\
         <div id=\"signed-out\" hidden>\
         <p>Signed out of this API.</p>\
         <p><a id=\"id-logout\" href=\"{id_logout}\">Sign out of Noite ID</a></p>\
         <p><a href=\"/auth/signin\">Sign in again</a></p>\
         </div>",
        display = escape_html(&session.principal_display),
        kind = escape_html(&session.principal_kind),
        id_logout = escape_html(&id_logout),
    );
    page("Account", "Your operator account", &body, ACCOUNT_JS)
}

/// `GET /auth/me`: who the session identifies.
async fn me(Extension(session): Extension<SessionAccess>) -> Response {
    no_store(
        Json(serde_json::json!({
            "principal": {
                "id": session.principal_id,
                "kind": session.principal_kind,
                "display": session.principal_display,
            },
        }))
        .into_response(),
    )
}

/// `POST /auth/logout`: revoke the calling session and clear its cookie.
/// POST plus the same-origin check: the cookie is ambient, so a bare POST
/// is not enough. The response offers the Noite ID logout URL too.
async fn logout(
    State(state): State<AppState>,
    Extension(session): Extension<SessionAccess>,
    headers: HeaderMap,
) -> Response {
    if !same_origin(&state, &headers) {
        return deny(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
            None,
        );
    }
    if authority::revoke_session(&state.pool, &session.session_id)
        .await
        .is_err()
    {
        return db_unavailable();
    }
    let _ = write_audit(
        &state.pool,
        &AuditEntry {
            actor_id: session.principal_id.clone(),
            grant_id: String::new(),
            action: "auth.logout".to_string(),
            project_id: None,
            target_id: None,
            sha: None,
            scopes: Vec::new(),
            outcome: "ok".to_string(),
        },
    )
    .await;
    state.state_sync.mark_dirty();
    no_store(
        (
            clear_cookie_headers(),
            Json(serde_json::json!({
                "ok": true,
                "noite_id_logout_url": format!("{}/logout", state.config.public_identity_origin()),
            })),
        )
            .into_response(),
    )
}

// ---------------------------------------------------------------------------
// Invite management (`instance:admin` bearer grants)
// ---------------------------------------------------------------------------

/// The grant an invite mints on redemption.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
struct InviteResource {
    #[serde(rename = "type")]
    resource_type: String,
    project_id: Option<String>,
    target_id: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
struct InviteRequest {
    scopes: Vec<String>,
    resource: Option<InviteResource>,
    label: Option<String>,
    ttl_secs: Option<i64>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
struct InviteResponse {
    id: String,
    invite_path: String,
    invite_url: String,
    expires_at: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
struct InviteSummary {
    id: String,
    label: String,
    scopes: Vec<String>,
    resource: serde_json::Value,
    created_at: String,
    expires_at: String,
    consumed_at: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
struct RevokedResponse {
    revoked: String,
}

/// `POST /api/v1/invites`: mint an operator invite (`instance:admin` only).
/// Creates a Noite ID invitation linked to a new operator principal and its
/// exact entitlement grant set. Redeeming the Noite ID link creates the
/// identity user and links it to that principal.
#[utoipa::path(
    post,
    path = "/api/v1/invites",
    request_body = InviteRequest,
    responses(
        (status = 200, description = "Invite minted; token shown once", body = InviteResponse),
        (status = 400, description = "Malformed scopes, resource, or TTL", body = AuthError),
        (status = 401, description = "No live grant", body = AuthError),
        (status = 403, description = "Caller is not an instance admin or the invite exceeds their grant", body = AuthError),
        (status = 503, description = "Runner authority unavailable", body = AuthError)
    ),
    security(("grant" = []))
)]
async fn create_invite(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Json(body): Json<InviteRequest>,
) -> Response {
    // The inviting principal must hold `instance:admin` — as an
    // entitlement or on any live bearer, not necessarily on the bearer
    // that authorized this call.
    let held_admin = match held_access(&state.pool, &access.principal_id).await {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "invite holds lookup unavailable");
            return db_unavailable();
        }
        Ok(held) => held,
    };
    if !held_admin
        .iter()
        .any(|a| a.allows(Scope::InstanceAdmin, None, None))
    {
        return deny(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Invites require an instance admin grant",
            None,
        );
    }
    if body.scopes.is_empty() {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_invite",
            "An invite needs at least one scope",
            None,
        );
    }
    let scopes = match parse_scope_list(&body.scopes) {
        Err(()) => {
            return deny(
                StatusCode::BAD_REQUEST,
                "invalid_invite",
                "Unknown scope; valid scopes are project:read, project:preview, project:replay, project:deploy, project:data:read, project:data:write, project:sandbox, instance:admin",
                None,
            );
        }
        Ok(scopes) => scopes,
    };
    let resource_wire = match body.resource {
        None => {
            return deny(
                StatusCode::BAD_REQUEST,
                "invalid_invite",
                "An invite needs a resource (instance, project, or target)",
                None,
            );
        }
        Some(resource) => resource,
    };
    let Some(resource) = resource_from_wire(
        &resource_wire.resource_type,
        resource_wire.project_id.clone(),
        resource_wire.target_id.clone(),
    ) else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_invite",
            "Malformed resource: instance takes no ids, project takes project_id, target takes both",
            None,
        );
    };
    let (_, project_id, target_id) = resource.parts();
    // Exactness invariant: every requested scope must be allowed by what
    // the inviting admin *holds* — never just the bearer that authorized
    // this call.
    for scope in &scopes {
        if !held_admin
            .iter()
            .any(|a| a.allows(*scope, project_id, target_id))
        {
            return deny(
                StatusCode::FORBIDDEN,
                "invite_exceeds_grant",
                "An invite cannot grant more than the inviting admin holds",
                None,
            );
        }
    }
    let ttl_secs = body.ttl_secs.unwrap_or(INVITATION_TTL_SECS);
    if !(60..=30 * 86400).contains(&ttl_secs) {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_invite",
            "ttl_secs must be between 60 and 30 days",
            None,
        );
    }
    let label = body.label.unwrap_or_default();
    if label.len() > 128 {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_invite",
            "label must be 128 characters or fewer",
            None,
        );
    }
    let mut tx = match authority::begin_immediate(&state.pool).await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "invite create unavailable");
            return db_unavailable();
        }
    };
    let display = if label.is_empty() {
        "invited-operator"
    } else {
        &label
    };
    let invitation = match authority::operator::create_invitation(
        &mut tx,
        NewInvitation {
            principal_id: None,
            display,
            scopes: &scopes,
            resource: &resource,
            label: &label,
            email: "",
            name: "",
            groups: &[],
            ttl_secs,
        },
    )
    .await
    {
        Ok(invitation) => invitation,
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "invite create unavailable");
            return db_unavailable();
        }
    };
    let result = write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "invite.create".to_string(),
            project_id: project_id.map(str::to_owned),
            target_id: Some(invitation.id.clone()),
            sha: None,
            scopes: scopes.clone(),
            outcome: "ok".to_string(),
        },
    )
    .await;
    if let Err(e) = result {
        tracing::error!(error = format!("{e:#}"), "invite create audit unavailable");
        return db_unavailable();
    }
    if tx.commit().await.is_err() {
        return db_unavailable();
    }
    state.state_sync.mark_dirty();
    let identity_origin = state.config.public_identity_origin();
    no_store(
        Json(InviteResponse {
            id: invitation.id,
            invite_path: format!("/signup#{}", invitation.token),
            invite_url: format!("{identity_origin}/signup#{}", invitation.token),
            expires_at: invitation.expires_at,
        })
        .into_response(),
    )
}

/// `GET /api/v1/invites`: every operator invite this runner minted, newest
/// first — digests and token values never leave the database.
#[utoipa::path(
    get,
    path = "/api/v1/invites",
    responses(
        (status = 200, description = "Invite history, newest first", body = Vec<InviteSummary>),
        (status = 401, description = "No live grant", body = AuthError),
        (status = 403, description = "Caller is not an instance admin", body = AuthError),
        (status = 503, description = "Runner authority unavailable", body = AuthError)
    ),
    security(("grant" = []))
)]
async fn list_invites(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
) -> Response {
    if !access.allows(Scope::InstanceAdmin, None, None) {
        return deny(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Invites require an instance admin grant",
            None,
        );
    }
    type InviteListRow = (
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        String,
        Option<String>,
    );
    let rows: Vec<InviteListRow> = match sqlx::query_as(
        "SELECT oi.id, oi.label, COALESCE((
                 SELECT e.scopes FROM entitlement e WHERE e.principal_id = oi.principal_id
                 ORDER BY e.created_at ASC, e.id ASC LIMIT 1
             ), '[]'),
             COALESCE((
                 SELECT e.resource_type FROM entitlement e WHERE e.principal_id = oi.principal_id
                 ORDER BY e.created_at ASC, e.id ASC LIMIT 1
             ), ''),
             (SELECT e.project_id FROM entitlement e WHERE e.principal_id = oi.principal_id
                 ORDER BY e.created_at ASC, e.id ASC LIMIT 1),
             (SELECT e.target_id FROM entitlement e WHERE e.principal_id = oi.principal_id
                 ORDER BY e.created_at ASC, e.id ASC LIMIT 1),
             oi.created_at, oi.expires_at, oi.consumed_at
             FROM operator_invitation oi ORDER BY oi.created_at DESC",
    )
    .fetch_all(&state.pool)
    .await
    {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "invite list unavailable");
            return db_unavailable();
        }
        Ok(rows) => rows,
    };
    let invites = rows
        .into_iter()
        .map(
            |(
                id,
                label,
                scopes_json,
                resource_type,
                project_id,
                target_id,
                created_at,
                expires_at,
                consumed_at,
            )| {
                let scopes = authority::parse_scopes(&scopes_json);
                let resource = match (resource_type.as_str(), &project_id, &target_id) {
                    ("", None, None) => serde_json::Value::Null,
                    (t, p, tg) => match Resource::read(t, p.clone(), tg.clone()) {
                        Some(r) => resource_wire(&r),
                        None => serde_json::Value::Null,
                    },
                };
                InviteSummary {
                    id,
                    label,
                    scopes: scopes.iter().map(|s| s.as_str().to_string()).collect(),
                    resource,
                    created_at,
                    expires_at,
                    consumed_at,
                }
            },
        )
        .collect::<Vec<_>>();
    no_store(Json(invites).into_response())
}

/// `DELETE /api/v1/invites/{id}`: kill an invite before it is redeemed. The
/// consumed marker doubles as the revocation marker: a redeemed invite is
/// already dead, so revoking one reads as done.
#[utoipa::path(
    delete,
    path = "/api/v1/invites/{id}",
    params(("id" = String, Path, description = "Invite id")),
    responses(
        (status = 200, description = "Invite revoked", body = RevokedResponse),
        (status = 401, description = "No live grant", body = AuthError),
        (status = 403, description = "Caller is not an instance admin", body = AuthError),
        (status = 404, description = "Unknown invite", body = AuthError),
        (status = 503, description = "Runner authority unavailable", body = AuthError)
    ),
    security(("grant" = []))
)]
async fn revoke_invite(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if !access.allows(Scope::InstanceAdmin, None, None) {
        return deny(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Invites require an instance admin grant",
            None,
        );
    }
    if id.is_empty() || id.len() > 128 {
        return deny(StatusCode::NOT_FOUND, "not_found", "Unknown invite", None);
    }
    let mut tx = match authority::begin_immediate(&state.pool).await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "invite revoke unavailable");
            return db_unavailable();
        }
    };
    let principal_id = match authority::operator::revoke_invitation(&mut tx, &id).await {
        Ok(Some(principal_id)) => principal_id,
        Ok(None) => {
            return deny(StatusCode::NOT_FOUND, "not_found", "Unknown invite", None);
        }
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "invite revoke unavailable");
            return db_unavailable();
        }
    };
    let scopes_json: String = sqlx::query_scalar(
        "SELECT COALESCE((SELECT scopes FROM entitlement WHERE principal_id = ? ORDER BY created_at ASC, id ASC LIMIT 1), '[]')",
    )
    .bind(&principal_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap_or_else(|_| "[]".to_string());
    let _ = write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "invite.revoke".to_string(),
            project_id: None,
            target_id: Some(id.clone()),
            sha: None,
            scopes: authority::parse_scopes(&scopes_json),
            outcome: "ok".to_string(),
        },
    )
    .await;
    if tx.commit().await.is_err() {
        return db_unavailable();
    }
    state.state_sync.mark_dirty();
    no_store(Json(RevokedResponse { revoked: id }).into_response())
}
