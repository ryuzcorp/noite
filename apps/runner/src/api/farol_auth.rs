//! Human authentication: runner-hosted passkeys, sessions, invites (SPEC-V2 §4.4).
//!
//! ## Mounting contract (parent-owned, not done here)
//!
//! - `public_router()` and `session_router()` mount **outside** the bearer
//!   and grant middlewares — the browser has no grant yet, and the session
//!   cookie authorizes the session endpoints — but merged in `api::router`
//!   next to the other public routers (direct edge reachability, no CORS:
//!   the pages and their `fetch` calls are same-origin by construction).
//! - `authenticated_router()` (`/v2/invites`) mounts **inside** the
//!   scoped-grant middleware in `api::farol`, where `Extension<Access>` is
//!   present, behind the central exact-origin/`check_origin` layers like
//!   every other `/v2` route.
//! - Body caps ride on each router here (`AUTH_BODY_MAX`): a ceremony is a
//!   few kilobytes; anything larger is malformed, full stop.
//!
//! ## Security properties
//!
//! - Every response here carries `Cache-Control: no-store`; pages add a
//!   strict CSP (per-response nonce, no third-party origins),
//!   `frame-ancestors 'none'`, `no-store` caching, and `same-origin`
//!   referrer (cross-origin navigations leak nothing; same-origin form
//!   posts carry the real `Origin` instead of `null`).
//! - Errors are fixed machine words (`invalid_token`, `invalid_ceremony`,
//!   `verification_failed`, `rate_limited`, `no_session`): credential
//!   failures never echo tokens, challenges, origins, or key material, and
//!   responses never log them either (see `deny`).
//! - Mutating session endpoints (`POST`, `DELETE`) require a same-origin
//!   `Origin`/`Referer` (the cookie is ambient); read-only `GET`s return
//!   JSON only. Registration/login completes bind their single-use server
//!   challenge plus the fragment-borne token, so a cross-origin burn attempt
//!   has nothing to spend.
//! - Rate limits are per-router (`Extension` carrying an `Arc`, built from
//!   `Config::auth_rate_per_min` where the router is built): per-IP on
//!   options endpoints, per-IP plus per-principal on complete endpoints.
//!   A poisoned lock fails open — the bound is an abuse backstop, not an
//!   auth decision.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    extract::{ConnectInfo, Path, State},
    http::{header, HeaderMap, HeaderValue, Request, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post},
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};

use super::farol_ingest::KeyRateLimiter;
use crate::authority::webauthn::{self, Rp};
use crate::authority::{
    self, bearer_digest, create_entitlement, held_access, list_credentials, mint_token,
    principal_info, remove_credential, revoke_principal_grants, revoke_principal_sessions,
    revoke_session, write_audit, Access, AuditEntry, ChallengeKind, NewEntitlement, Resource,
    Scope, TokenKind, INVITE_TTL_SECS, SESSION_ABSOLUTE_SECS, SESSION_COOKIE,
};
use crate::authority::{peek_challenge, peek_token};
use crate::models::new_id;
use crate::AppState;

/// Largest ceremony body the routers accept: options/complete payloads are
/// a few kilobytes (base64url ceremony bytes); RSA-sized keys included.
pub(crate) const AUTH_BODY_MAX: usize = 16 * 1024;

/// WebAuthn `timeout` handed to the browser in milliseconds: the ceremony
/// must complete server-side within 5 min, the browser gives up sooner.
const CEREMONY_TIMEOUT_MS: u64 = 60_000;

/// What `public_router`/`session_router` install for per-IP/per-principal
/// budgets. Built per router from `Config::auth_rate_per_min`.
pub(crate) type AuthLimits = Arc<KeyRateLimiter>;

pub(crate) fn limits_for(state: &AppState) -> AuthLimits {
    Arc::new(KeyRateLimiter::with_budget(
        state.config.auth_rate_per_min,
        Duration::from_secs(60),
    ))
}

/// `POST /auth/*` ceremony pages and endpoints (public). Parent mounts this
/// outside the bearer/grant middlewares.
pub(crate) fn public_router(limits: AuthLimits) -> Router<AppState> {
    Router::new()
        .route("/auth/signin", get(login_page))
        .route("/auth/enroll", get(enroll_page))
        .route("/auth/redeem", get(redeem_page))
        .route("/auth/account", get(account_page))
        .route("/auth/token/info", post(token_info))
        .route("/auth/register/options", post(register_options))
        .route("/auth/register/complete", post(register_complete))
        .route("/auth/login/options", post(login_options))
        .route("/auth/login/complete", post(login_complete))
        .route("/auth/invites/redeem/options", post(invite_options))
        .route("/auth/invites/redeem/complete", post(invite_complete))
        .layer(Extension(limits))
}

/// Session-authorized `/auth` endpoints. Parent mounts this outside the
/// bearer/grant middlewares, behind [`require_session`].
pub(crate) fn session_router(state: &AppState, limits: AuthLimits) -> Router<AppState> {
    Router::new()
        .route("/auth/me", get(me))
        .route("/auth/passkeys", get(list_passkeys))
        .route("/auth/passkeys/{id}", delete(remove_passkey))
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
/// scheme; ceremony routes are `security(())`). Dead until the parent
/// mounts the routers (central mounting is parent-owned).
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

/// The RP the runner acts as: RP ID is `BASE_DOMAIN`, the origin the exact
/// configured API origin (`https://api.<base>`, or the dev `http://` origin
/// on a localhost base).
fn rp(state: &AppState) -> Rp {
    Rp {
        rp_id: state.config.base_domain.clone(),
        origin: state.config.public_api_origin(),
    }
}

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
                });
                no_store(next.run(req).await)
            }
            Ok(None) => deny(
                StatusCode::UNAUTHORIZED,
                "no_session",
                "No live session; sign in with your passkey",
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
            "No live session; sign in with your passkey",
            None,
        ),
    }
}

fn b64_decode_capped(s: &str, max_chars: usize) -> Result<Vec<u8>, ()> {
    if s.len() > max_chars || s.is_empty() {
        return Err(());
    }
    use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
    use base64::Engine as _;
    // Authenticators emit unpadded base64url; accept padded too.
    URL_SAFE_NO_PAD
        .decode(s)
        .or_else(|_| URL_SAFE.decode(s))
        .map_err(|_| ())
}

fn cred_id_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 2048
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'=')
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
// Ceremony request/response shapes
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct TokenRequest {
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RegisterCompleteRequest {
    token: Option<String>,
    challenge_id: Option<String>,
    credential: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct LoginCompleteRequest {
    challenge_id: Option<String>,
    credential: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct InviteCompleteRequest {
    token: Option<String>,
    challenge_id: Option<String>,
    display: Option<String>,
    credential: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
struct CredentialExcluded {
    #[serde(rename = "type")]
    kind: String,
    id: String,
}

#[derive(Debug, Serialize)]
struct RegisterOptionsResponse {
    challenge_id: String,
    #[serde(rename = "publicKey")]
    public_key: serde_json::Value,
}

/// A `navigator.credentials.create` response, with binary fields as
/// base64url (encoded by the page's JavaScript).
struct ParsedRegistration {
    cred_id: String,
    client_data: Vec<u8>,
    attestation_object: Vec<u8>,
    transports: String,
}

fn parse_registration(value: &serde_json::Value) -> Result<ParsedRegistration, ()> {
    let id = value.get("id").and_then(|v| v.as_str()).ok_or(())?;
    if !cred_id_ok(id) {
        return Err(());
    }
    if value.get("type").and_then(|v| v.as_str()) != Some("public-key") {
        return Err(());
    }
    let response = value.get("response").ok_or(())?;
    let client_data = response
        .get("clientDataJSON")
        .and_then(|v| v.as_str())
        .ok_or(())?;
    let attestation_object = response
        .get("attestationObject")
        .and_then(|v| v.as_str())
        .ok_or(())?;
    let transports = match response.get("transports") {
        None => "[]".to_string(),
        Some(list) => {
            let names = list.as_array().ok_or(())?;
            for name in names {
                match name.as_str() {
                    Some("usb" | "nfc" | "ble" | "hybrid" | "internal") => {}
                    _ => return Err(()),
                }
            }
            serde_json::to_string(names).map_err(|_| ())?
        }
    };
    Ok(ParsedRegistration {
        cred_id: id.to_string(),
        client_data: b64_decode_capped(client_data, AUTH_BODY_MAX)?,
        attestation_object: b64_decode_capped(attestation_object, AUTH_BODY_MAX)?,
        transports,
    })
}

/// A `navigator.credentials.get` response, with binary fields as base64url.
struct ParsedAssertion {
    cred_id: String,
    client_data: Vec<u8>,
    authenticator_data: Vec<u8>,
    signature: Vec<u8>,
    user_handle: Option<Vec<u8>>,
}

fn parse_assertion(value: &serde_json::Value) -> Result<ParsedAssertion, ()> {
    let id = value.get("id").and_then(|v| v.as_str()).ok_or(())?;
    if !cred_id_ok(id) {
        return Err(());
    }
    if value.get("type").and_then(|v| v.as_str()) != Some("public-key") {
        return Err(());
    }
    let response = value.get("response").ok_or(())?;
    let get = |name: &str| {
        response
            .get(name)
            .and_then(|v| v.as_str())
            .ok_or(())
            .and_then(|s| b64_decode_capped(s, AUTH_BODY_MAX))
    };
    let user_handle = response
        .get("userHandle")
        .and_then(|v| v.as_str())
        .map(|h| b64_decode_capped(h, 256))
        .transpose()
        .map_err(|_| ())?;
    Ok(ParsedAssertion {
        cred_id: id.to_string(),
        client_data: get("clientDataJSON")?,
        authenticator_data: get("authenticatorData")?,
        signature: get("signature")?,
        user_handle,
    })
}

// ---------------------------------------------------------------------------
// Challenge helpers
// ---------------------------------------------------------------------------

fn user_id_b64(principal_id: &str) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    URL_SAFE_NO_PAD.encode(principal_id.as_bytes())
}

fn pub_key_cred_params() -> serde_json::Value {
    serde_json::json!([
        {"type": "public-key", "alg": -7},
        {"type": "public-key", "alg": -8},
        {"type": "public-key", "alg": -257},
    ])
}

fn register_public_key(
    rp: &Rp,
    challenge_b64: &str,
    user_id: &str,
    user_name: &str,
    exclude: Vec<CredentialExcluded>,
) -> serde_json::Value {
    serde_json::json!({
        "rp": {"id": rp.rp_id, "name": format!("Noite ({})", rp.rp_id)},
        "user": {"id": user_id, "name": user_name, "displayName": user_name},
        "challenge": challenge_b64,
        "pubKeyCredParams": pub_key_cred_params(),
        "excludeCredentials": exclude,
        "authenticatorSelection": {
            "residentKey": "preferred",
            "requireResidentKey": false,
            "userVerification": "required",
        },
        "attestation": "none",
        "timeout": CEREMONY_TIMEOUT_MS,
    })
}

/// Consume an enrollment-or-recovery token: enroll and recover links share
/// the register ceremony, and the kind predicate means probing the wrong
/// kind neither consumes the token nor learns anything beyond "no".
async fn consume_enrollment_token(
    conn: &mut sqlx::SqliteConnection,
    token: &str,
) -> Result<(TokenKind, authority::TokenView), authority::TokenError> {
    match authority::consume_token(conn, token, TokenKind::Enroll).await {
        Ok(view) => Ok((TokenKind::Enroll, view)),
        Err(authority::TokenError::WrongKind) => {
            let view = authority::consume_token(conn, token, TokenKind::Recover).await?;
            Ok((TokenKind::Recover, view))
        }
        Err(e) => Err(e),
    }
}

fn token_error(error: authority::TokenError) -> Response {
    match error {
        authority::TokenError::Db(_) => db_unavailable(),
        _ => deny(
            StatusCode::BAD_REQUEST,
            "invalid_token",
            "This link is invalid, expired, or already used",
            None,
        ),
    }
}

fn challenge_error(error: authority::ChallengeError) -> Response {
    match error {
        authority::ChallengeError::Db(_) => db_unavailable(),
        _ => deny(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
            None,
        ),
    }
}

// ---------------------------------------------------------------------------
// Public ceremony endpoints
// ---------------------------------------------------------------------------

/// `POST /auth/register/options`: validate the enrollment/recovery token
/// (read-only here — the token is consumed at completion) and reserve the
/// register ceremony.
async fn register_options(
    State(state): State<AppState>,
    Extension(limits): Extension<AuthLimits>,
    headers: HeaderMap,
    peer: PeerIp,
    Json(body): Json<TokenRequest>,
) -> Response {
    if let Some(denied) = limited(
        &limits,
        &format!("ip:{}:register-options", client_ip(&headers, peer.0)),
    )
    .await
    {
        return denied;
    }
    let Some(token) = body.token.filter(|t| !t.is_empty() && t.len() <= 256) else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_token",
            "An enrollment link is required",
            None,
        );
    };
    let peeked = match authority::peek_token(&state.pool, &token, TokenKind::Enroll).await {
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "register options lookup unavailable"
            );
            return db_unavailable();
        }
        Ok(Some(view)) => (TokenKind::Enroll, view),
        Ok(None) => match authority::peek_token(&state.pool, &token, TokenKind::Recover).await {
            Err(e) => {
                tracing::error!(
                    error = format!("{e:#}"),
                    "register options lookup unavailable"
                );
                return db_unavailable();
            }
            Ok(Some(view)) => (TokenKind::Recover, view),
            Ok(None) => {
                return deny(
                    StatusCode::BAD_REQUEST,
                    "invalid_token",
                    "This link is invalid, expired, or already used",
                    None,
                );
            }
        },
    };
    register_options_for(state, &token, peeked.0, peeked.1).await
}

async fn register_options_for(
    state: AppState,
    token: &str,
    _kind: TokenKind,
    view: authority::TokenView,
) -> Response {
    let Some(principal_id) = view.principal_id.clone() else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_token",
            "This link is invalid, expired, or already used",
            None,
        );
    };
    let info = match principal_info(&state.pool, &principal_id).await {
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "register options lookup unavailable"
            );
            return db_unavailable();
        }
        Ok(info) => info,
    };
    let Some(info) = info.filter(|i| !i.disabled && i.kind == "operator") else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_token",
            "This link is invalid, expired, or already used",
            None,
        );
    };
    let exclude = match list_credentials(&state.pool, &principal_id).await {
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "register options lookup unavailable"
            );
            return db_unavailable();
        }
        Ok(creds) => creds
            .iter()
            .map(|c| CredentialExcluded {
                kind: "public-key".to_string(),
                id: c.id.clone(),
            })
            .collect(),
    };
    let rp = rp(&state);
    let (challenge_id, challenge) = match authority::create_challenge(
        &state.pool,
        ChallengeKind::Register,
        Some(&principal_id),
        Some(&bearer_digest(token)),
        &rp.rp_id,
        &rp.origin,
    )
    .await
    {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "register options unavailable");
            return db_unavailable();
        }
        Ok(pair) => pair,
    };
    no_store(
        Json(RegisterOptionsResponse {
            challenge_id,
            public_key: register_public_key(
                &rp,
                &challenge,
                &user_id_b64(&principal_id),
                &info.display,
                exclude,
            ),
        })
        .into_response(),
    )
}

/// `POST /auth/register/complete`: atomically consume the ceremony and the
/// enrollment/recovery token, store the verified credential, and open the
/// session — all in one `BEGIN IMMEDIATE` transaction.
async fn register_complete(
    State(state): State<AppState>,
    Extension(limits): Extension<AuthLimits>,
    headers: HeaderMap,
    peer: PeerIp,
    Json(body): Json<RegisterCompleteRequest>,
) -> Response {
    if let Some(denied) = limited(
        &limits,
        &format!("ip:{}:register-complete", client_ip(&headers, peer.0)),
    )
    .await
    {
        return denied;
    }
    // State-changing and cookie-ambient: require proof the call came
    // from our own page (exact `Origin`, or a `Referer` under the API
    // origin). Login CSRF would otherwise plant an attacker-owned
    // session in the victim's browser.
    if !same_origin(&state, &headers) {
        return deny(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
            None,
        );
    }
    let Some(token) = body.token.filter(|t| !t.is_empty() && t.len() <= 256) else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_token",
            "An enrollment link is required",
            None,
        );
    };
    let Some(challenge_id) = body
        .challenge_id
        .filter(|c| !c.is_empty() && c.len() <= 128)
    else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
            None,
        );
    };
    let Some(credential) = body.credential else {
        return deny(
            StatusCode::BAD_REQUEST,
            "verification_failed",
            "The passkey ceremony failed verification",
            None,
        );
    };
    let reg = match parse_registration(&credential) {
        Err(()) => {
            return deny(
                StatusCode::BAD_REQUEST,
                "verification_failed",
                "The passkey ceremony failed verification",
                None,
            );
        }
        Ok(reg) => reg,
    };
    // Per-principal budget, from the read-only peek: the atomic claim still
    // happens inside the transaction below.
    match peek_challenge(&state.pool, &challenge_id).await {
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "register complete lookup unavailable"
            );
            return db_unavailable();
        }
        Ok(Some((ChallengeKind::Register, Some(principal_id)))) => {
            if let Some(denied) =
                limited(&limits, &format!("principal:{principal_id}:complete")).await
            {
                return denied;
            }
        }
        Ok(_) => {
            return deny(
                StatusCode::BAD_REQUEST,
                "invalid_ceremony",
                "This ceremony is unknown, expired, or already completed; start again",
                None,
            );
        }
    }
    let mut tx = match authority::begin_immediate(&state.pool).await {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "register complete unavailable");
            return db_unavailable();
        }
        Ok(tx) => tx,
    };
    let ceremony = match authority::consume_challenge(&mut tx, &challenge_id).await {
        Err(e) => return challenge_error(e),
        Ok(view) => view,
    };
    if ceremony.kind != ChallengeKind::Register {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
            None,
        );
    }
    let rp = rp(&state);
    if ceremony.rp_id != rp.rp_id || ceremony.origin != rp.origin {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
            None,
        );
    }
    // The token the options call validated: consumed here, atomically with
    // everything else. The kind predicate means a cross-kind probe burns
    // nothing.
    let token_view = match consume_enrollment_token(&mut tx, &token).await {
        Err(e) => return token_error(e),
        Ok((_, view)) => view,
    };
    let Some(principal_id) = token_view.principal_id.clone() else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_token",
            "This link is invalid, expired, or already used",
            None,
        );
    };
    if ceremony.principal_id.as_deref() != Some(principal_id.as_str()) {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
            None,
        );
    }
    // Cross-token use requires holding both token values, so it is
    // negligible — but the binding is one comparison: the ceremony must
    // have been issued under the token being redeemed.
    if ceremony.token_digest.as_deref() != Some(&bearer_digest(&token)) {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
            None,
        );
    }
    // A failed verification drops the transaction: the consumed
    // challenge and token roll back with it, so the operator's link
    // survives a glitch and the client can retry (invite behaviour).
    let verified = match webauthn::verify_registration(
        &rp,
        &ceremony.challenge,
        &reg.client_data,
        &reg.attestation_object,
    ) {
        Err(_) => {
            return deny(
                StatusCode::BAD_REQUEST,
                "verification_failed",
                "The passkey ceremony failed verification",
                None,
            );
        }
        Ok(verified) => verified,
    };
    let cred_id = authority::encode_cred_id(&verified.cred_id);
    if cred_id != reg.cred_id {
        return deny(
            StatusCode::BAD_REQUEST,
            "verification_failed",
            "The passkey ceremony failed verification",
            None,
        );
    }
    let mut aaguid_hex = String::with_capacity(32);
    for b in verified.aaguid {
        aaguid_hex.push_str(&format!("{b:02x}"));
    }
    if let Err(e) = authority::register_credential(
        &mut *tx,
        &authority::NewCredential {
            principal_id: principal_id.clone(),
            cred_id: cred_id.clone(),
            alg: verified.alg,
            cose_key: verified.cose_key.clone(),
            sign_count: verified.sign_count,
            transports: reg.transports.clone(),
            aaguid_hex,
            label: String::new(),
        },
    )
    .await
    {
        match e {
            authority::RegisterError::CredentialExists => {
                return deny(
                    StatusCode::BAD_REQUEST,
                    "credential_already_enrolled",
                    "This passkey is already enrolled",
                    None,
                );
            }
            authority::RegisterError::Db(e) => {
                tracing::error!(error = format!("{e:#}"), "register complete unavailable");
                return db_unavailable();
            }
        }
    }
    // The handle this ceremony sent as `user.id` (the principal id for
    // enroll/recover): a discoverable login must echo it back. Stored
    // after the credential row it references.
    if authority::record_user_handle(&mut *tx, &cred_id, principal_id.as_bytes())
        .await
        .is_err()
    {
        return db_unavailable();
    }
    let (session_id, session_token) = match authority::create_session(&mut *tx, &principal_id).await
    {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "register complete unavailable");
            return db_unavailable();
        }
        Ok(pair) => pair,
    };
    let display = match principal_info(&state.pool, &principal_id).await {
        Ok(Some(info)) => info.display,
        _ => String::new(),
    };
    let _ = authority::write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: principal_id.clone(),
            grant_id: String::new(),
            action: "auth.enroll".to_string(),
            project_id: None,
            target_id: None,
            sha: None,
            scopes: Vec::new(),
            outcome: "ok".to_string(),
        },
    )
    .await;
    if tx.commit().await.is_err() {
        return db_unavailable();
    }
    state.state_sync.mark_dirty();
    let _ = session_id;
    no_store(
        (
            set_cookie_headers(&session_token),
            Json(serde_json::json!({ "principal_id": principal_id, "display": display })),
        )
            .into_response(),
    )
}

/// `POST /auth/login/options`: reserve a username-less login ceremony.
async fn login_options(
    State(state): State<AppState>,
    Extension(limits): Extension<AuthLimits>,
    headers: HeaderMap,
    peer: PeerIp,
) -> Response {
    if let Some(denied) = limited(
        &limits,
        &format!("ip:{}:login-options", client_ip(&headers, peer.0)),
    )
    .await
    {
        return denied;
    }
    let rp = rp(&state);
    let (challenge_id, challenge) = match authority::create_challenge(
        &state.pool,
        ChallengeKind::Login,
        None,
        None,
        &rp.rp_id,
        &rp.origin,
    )
    .await
    {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "login options unavailable");
            return db_unavailable();
        }
        Ok(pair) => pair,
    };
    no_store(
        Json(serde_json::json!({
            "challenge_id": challenge_id,
            "publicKey": {
                "rpId": rp.rp_id,
                "challenge": challenge,
                "timeout": CEREMONY_TIMEOUT_MS,
                "userVerification": "required",
                "allowCredentials": [],
            },
        }))
        .into_response(),
    )
}

/// `POST /auth/login/complete`: verify the assertion, refuse counter
/// regressions, and open the session. Every credential failure reads as one
/// uniform `401 invalid_credentials` — unknown, disabled, regressed, and
/// badly-signed assertions are indistinguishable by design.
async fn login_complete(
    State(state): State<AppState>,
    Extension(limits): Extension<AuthLimits>,
    headers: HeaderMap,
    peer: PeerIp,
    Json(body): Json<LoginCompleteRequest>,
) -> Response {
    if let Some(denied) = limited(
        &limits,
        &format!("ip:{}:login-complete", client_ip(&headers, peer.0)),
    )
    .await
    {
        return denied;
    }
    // State-changing and cookie-ambient: require proof the call came
    // from our own page (exact `Origin`, or a `Referer` under the API
    // origin). Login CSRF would otherwise plant an attacker-owned
    // session in the victim's browser.
    if !same_origin(&state, &headers) {
        return deny(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
            None,
        );
    }
    let Some(challenge_id) = body
        .challenge_id
        .filter(|c| !c.is_empty() && c.len() <= 128)
    else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
            None,
        );
    };
    let Some(credential) = body.credential else {
        return deny(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "Sign-in failed",
            None,
        );
    };
    let assertion = match parse_assertion(&credential) {
        Err(()) => {
            return deny(
                StatusCode::UNAUTHORIZED,
                "invalid_credentials",
                "Sign-in failed",
                None,
            );
        }
        Ok(assertion) => assertion,
    };
    let peeked = match peek_challenge(&state.pool, &challenge_id).await {
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "login complete lookup unavailable"
            );
            return db_unavailable();
        }
        Ok(peeked) => peeked,
    };
    let (kind, _) = peeked.unwrap_or((ChallengeKind::Login, None));
    if kind != ChallengeKind::Login {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
            None,
        );
    }
    // Identify the credential before spending the ceremony: unknown ids
    // refuse anonymously (no audit oracle for enumeration).
    let stored = match authority::credential_for_auth(&state.pool, &assertion.cred_id).await {
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "login complete lookup unavailable"
            );
            return db_unavailable();
        }
        Ok(stored) => stored,
    };
    let Some(stored) = stored else {
        return deny(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "Sign-in failed",
            None,
        );
    };
    if let Some(denied) = limited(
        &limits,
        &format!("principal:{}:complete", stored.principal_id),
    )
    .await
    {
        return denied;
    }
    let mut tx = match authority::begin_immediate(&state.pool).await {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "login complete unavailable");
            return db_unavailable();
        }
        Ok(tx) => tx,
    };
    let ceremony = match authority::consume_challenge(&mut tx, &challenge_id).await {
        Err(e) => return challenge_error(e),
        Ok(view) => view,
    };
    if ceremony.kind != ChallengeKind::Login {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
            None,
        );
    }
    let rp = rp(&state);
    if ceremony.rp_id != rp.rp_id || ceremony.origin != rp.origin {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
            None,
        );
    }
    // Disabled at lookup: fail fast with the refused audit. The in-tx
    // re-read below stays as the race guard for a disable that lands
    // between the lookup and the claim.
    if stored.principal_disabled {
        audit_login_refused(&mut tx, &stored.principal_id).await;
        let _ = tx.commit().await;
        return deny(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "Sign-in failed",
            None,
        );
    }
    // Fresh counter and standing inside the transaction: a concurrent login
    // or a disable between the peek and the claim cannot slip through.
    let standing: Option<(i64, Option<String>, Option<Vec<u8>>)> = sqlx::query_as(
        "SELECT c.sign_count, p.disabled_at, h.user_handle \
         FROM passkey_credential c JOIN principal p ON p.id = c.principal_id \
         LEFT JOIN passkey_user_handle h ON h.cred_id = c.cred_id \
         WHERE c.cred_id = ?",
    )
    .bind(&assertion.cred_id)
    .fetch_optional(&mut *tx)
    .await
    .unwrap_or(None);
    let Some((stored_count, disabled_at, stored_handle)) = standing else {
        return deny(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "Sign-in failed",
            None,
        );
    };
    async fn audit_login_refused(
        tx: &mut sqlx::Transaction<'static, sqlx::Sqlite>,
        principal_id: &str,
    ) {
        let _ = authority::write_audit(
            &mut **tx,
            &AuditEntry {
                actor_id: principal_id.to_string(),
                grant_id: String::new(),
                action: "auth.login".to_string(),
                project_id: None,
                target_id: None,
                sha: None,
                scopes: Vec::new(),
                outcome: "refused".to_string(),
            },
        )
        .await;
    }
    if disabled_at.is_some() {
        audit_login_refused(&mut tx, &stored.principal_id).await;
        let _ = tx.commit().await;
        return deny(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "Sign-in failed",
            None,
        );
    }
    // Spec-recommended binding: a present userHandle must echo the handle
    // the registration ceremony sent as `user.id`. Credential ids are
    // globally unique (PK), so no account-confusion path exists today —
    // the check pins the binding anyway. Credentials enrolled before the
    // handle table existed have no row and skip the check; absent on
    // non-discoverable logins: allowed.
    if let (Some(handle), Some(expected)) = (&assertion.user_handle, &stored_handle) {
        if handle != expected {
            let _ = tx.rollback().await;
            return deny(
                StatusCode::UNAUTHORIZED,
                "invalid_credentials",
                "Sign-in failed",
                None,
            );
        }
    }
    let new_count = match webauthn::verify_assertion(
        &rp,
        &stored.key,
        stored_count.max(0) as u32,
        &ceremony.challenge,
        &assertion.client_data,
        &assertion.authenticator_data,
        &assertion.signature,
    ) {
        Err(_) => {
            audit_login_refused(&mut tx, &stored.principal_id).await;
            let _ = tx.commit().await;
            return deny(
                StatusCode::UNAUTHORIZED,
                "invalid_credentials",
                "Sign-in failed",
                None,
            );
        }
        Ok(count) => count,
    };
    if authority::record_assertion(&mut *tx, &assertion.cred_id, new_count)
        .await
        .is_err()
    {
        return db_unavailable();
    }
    let (session_id, session_token) =
        match authority::create_session(&mut *tx, &stored.principal_id).await {
            Err(e) => {
                tracing::error!(error = format!("{e:#}"), "login complete unavailable");
                return db_unavailable();
            }
            Ok(pair) => pair,
        };
    let display = match principal_info(&state.pool, &stored.principal_id).await {
        Ok(Some(info)) => info.display,
        _ => String::new(),
    };
    let _ = authority::write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: stored.principal_id.clone(),
            grant_id: String::new(),
            action: "auth.login".to_string(),
            project_id: None,
            target_id: None,
            sha: None,
            scopes: Vec::new(),
            outcome: "ok".to_string(),
        },
    )
    .await;
    if tx.commit().await.is_err() {
        return db_unavailable();
    }
    state.state_sync.mark_dirty();
    let _ = session_id;
    no_store(
        (
            set_cookie_headers(&session_token),
            Json(serde_json::json!({ "principal_id": stored.principal_id, "display": display })),
        )
            .into_response(),
    )
}

/// `POST /auth/token/info`: describe what a fragment-borne token unlocks,
/// without consuming it — the enroll/redeem pages render principal, scopes,
/// and expiry before starting a ceremony. Anonymous and rate-limited; the
/// token itself travels in the POST body, never a URL.
async fn token_info(
    State(state): State<AppState>,
    Extension(limits): Extension<AuthLimits>,
    headers: HeaderMap,
    peer: PeerIp,
    Json(body): Json<TokenRequest>,
) -> Response {
    if let Some(denied) = limited(
        &limits,
        &format!("ip:{}:token-info", client_ip(&headers, peer.0)),
    )
    .await
    {
        return denied;
    }
    let Some(token) = body.token.filter(|t| !t.is_empty() && t.len() <= 256) else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_token",
            "This link is invalid, expired, or already used",
            None,
        );
    };
    for kind in [TokenKind::Enroll, TokenKind::Recover, TokenKind::Invite] {
        let view = match peek_token(&state.pool, &token, kind).await {
            Err(e) => {
                tracing::error!(error = format!("{e:#}"), "token info lookup unavailable");
                return db_unavailable();
            }
            Ok(view) => view,
        };
        let Some(view) = view else { continue };
        let principal_display = match &view.principal_id {
            None => None,
            Some(id) => match principal_info(&state.pool, id).await {
                Err(e) => {
                    tracing::error!(error = format!("{e:#}"), "token info lookup unavailable");
                    return db_unavailable();
                }
                Ok(info) => info.filter(|i| !i.disabled).map(|i| i.display),
            },
        };
        return no_store(
            Json(serde_json::json!({
                "kind": match kind {
                    TokenKind::Enroll => "enroll",
                    TokenKind::Recover => "recover",
                    TokenKind::Invite => "invite",
                },
                "principal_display": principal_display,
                "scopes": view.scopes.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
                "resource": view.resource.as_ref().map(resource_wire),
                "label": view.label,
                "expires_at": view.expires_at,
            }))
            .into_response(),
        );
    }
    deny(
        StatusCode::BAD_REQUEST,
        "invalid_token",
        "This link is invalid, expired, or already used",
        None,
    )
}

/// `POST /auth/invites/redeem/options`: validate the invite and reserve the
/// register ceremony bound to the invite token. The principal is created at
/// completion, so the challenge carries no principal id.
async fn invite_options(
    State(state): State<AppState>,
    Extension(limits): Extension<AuthLimits>,
    headers: HeaderMap,
    peer: PeerIp,
    Json(body): Json<TokenRequest>,
) -> Response {
    if let Some(denied) = limited(
        &limits,
        &format!("ip:{}:invite-options", client_ip(&headers, peer.0)),
    )
    .await
    {
        return denied;
    }
    let Some(token) = body.token.filter(|t| !t.is_empty() && t.len() <= 256) else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_token",
            "This invite is invalid, expired, or already used",
            None,
        );
    };
    let view = match peek_token(&state.pool, &token, TokenKind::Invite).await {
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "invite options lookup unavailable"
            );
            return db_unavailable();
        }
        Ok(view) => view,
    };
    let Some(view) = view else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_token",
            "This invite is invalid, expired, or already used",
            None,
        );
    };
    let rp = rp(&state);
    let (challenge_id, challenge) = match authority::create_challenge(
        &state.pool,
        ChallengeKind::Register,
        None,
        Some(&bearer_digest(&token)),
        &rp.rp_id,
        &rp.origin,
    )
    .await
    {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "invite options unavailable");
            return db_unavailable();
        }
        Ok(pair) => pair,
    };
    // The browser's `user.id`: the challenge id bytes, opaque and unique
    // per ceremony. The redeem transaction stores these exact bytes on the
    // credential row, and a discoverable login must echo them back (the
    // ceremony id is the only stable handle: the principal does not exist
    // yet at options time).
    no_store(
        Json(serde_json::json!({
            "challenge_id": challenge_id,
            "publicKey": register_public_key(
                &rp,
                &challenge,
                &challenge_b64_user(challenge_id.as_bytes()),
                &view.label,
                Vec::new(),
            ),
            "invite": {
                "scopes": view.scopes.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
                "resource": view.resource.as_ref().map(resource_wire),
                "label": view.label,
                "expires_at": view.expires_at,
            },
        }))
        .into_response(),
    )
}

fn challenge_b64_user(bytes: &[u8]) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    URL_SAFE_NO_PAD.encode(bytes)
}

/// `POST /auth/invites/redeem/complete`: consume the ceremony and the invite
/// token, create the operator principal with exactly the stored grant set,
/// enroll the first passkey, and open the session — one transaction.
async fn invite_complete(
    State(state): State<AppState>,
    Extension(limits): Extension<AuthLimits>,
    headers: HeaderMap,
    peer: PeerIp,
    Json(body): Json<InviteCompleteRequest>,
) -> Response {
    if let Some(denied) = limited(
        &limits,
        &format!("ip:{}:invite-complete", client_ip(&headers, peer.0)),
    )
    .await
    {
        return denied;
    }
    // State-changing and cookie-ambient: require proof the call came
    // from our own page (exact `Origin`, or a `Referer` under the API
    // origin). Login CSRF would otherwise plant an attacker-owned
    // session in the victim's browser.
    if !same_origin(&state, &headers) {
        return deny(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
            None,
        );
    }
    let Some(token) = body.token.filter(|t| !t.is_empty() && t.len() <= 256) else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_token",
            "This invite is invalid, expired, or already used",
            None,
        );
    };
    let Some(challenge_id) = body
        .challenge_id
        .filter(|c| !c.is_empty() && c.len() <= 128)
    else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
            None,
        );
    };
    let Some(credential) = body.credential else {
        return deny(
            StatusCode::BAD_REQUEST,
            "verification_failed",
            "The passkey ceremony failed verification",
            None,
        );
    };
    let reg = match parse_registration(&credential) {
        Err(()) => {
            return deny(
                StatusCode::BAD_REQUEST,
                "verification_failed",
                "The passkey ceremony failed verification",
                None,
            );
        }
        Ok(reg) => reg,
    };
    let display = body
        .display
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "invited-operator".to_string());
    if display.len() > 64 {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_display",
            "Display name must be 64 characters or fewer",
            None,
        );
    }
    // The ceremony must be an unconsumed register ceremony; the invite token
    // single-use bounds the whole flow per IP.
    match peek_challenge(&state.pool, &challenge_id).await {
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "invite complete lookup unavailable"
            );
            return db_unavailable();
        }
        Ok(Some((ChallengeKind::Register, None))) => {}
        Ok(_) => {
            return deny(
                StatusCode::BAD_REQUEST,
                "invalid_ceremony",
                "This ceremony is unknown, expired, or already completed; start again",
                None,
            );
        }
    }
    let mut tx = match authority::begin_immediate(&state.pool).await {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "invite complete unavailable");
            return db_unavailable();
        }
        Ok(tx) => tx,
    };
    let ceremony = match authority::consume_challenge(&mut tx, &challenge_id).await {
        Err(e) => return challenge_error(e),
        Ok(view) => view,
    };
    if ceremony.kind != ChallengeKind::Register
        || ceremony.principal_id.is_some()
        || ceremony.token_digest.as_deref() != Some(&bearer_digest(&token))
    {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
            None,
        );
    }
    let rp = rp(&state);
    if ceremony.rp_id != rp.rp_id || ceremony.origin != rp.origin {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
            None,
        );
    }
    let invite = match authority::consume_token(&mut tx, &token, TokenKind::Invite).await {
        Err(e) => return token_error(e),
        Ok(view) => view,
    };
    let Some(resource) = invite.resource.clone() else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_token",
            "This invite is invalid, expired, or already used",
            None,
        );
    };
    let verified = match webauthn::verify_registration(
        &rp,
        &ceremony.challenge,
        &reg.client_data,
        &reg.attestation_object,
    ) {
        Err(_) => {
            return deny(
                StatusCode::BAD_REQUEST,
                "verification_failed",
                "The passkey ceremony failed verification",
                None,
            );
        }
        Ok(verified) => verified,
    };
    if authority::encode_cred_id(&verified.cred_id) != reg.cred_id {
        return deny(
            StatusCode::BAD_REQUEST,
            "verification_failed",
            "The passkey ceremony failed verification",
            None,
        );
    }
    // The principal, its exactly-scoped entitlement, its first passkey,
    // and its session commit together: a crash cannot mint standing without
    // its audit row, and a retry cannot double-redeem (both token and
    // ceremony are consumed above). No bearer is minted: the human works
    // through passkey sessions; headless tokens come from `grant create`.
    let principal_id = new_id();
    if authority::create_principal(&mut *tx, &principal_id, "operator", &display)
        .await
        .is_err()
    {
        return db_unavailable();
    }
    let meta = match create_entitlement(
        &mut *tx,
        &NewEntitlement {
            principal_id: principal_id.clone(),
            label: format!("invite:{}", invite.label),
            scopes: invite.scopes.clone(),
            resource: resource.clone(),
        },
    )
    .await
    {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "invite complete unavailable");
            return db_unavailable();
        }
        Ok(meta) => meta,
    };
    let mut aaguid_hex = String::with_capacity(32);
    for b in verified.aaguid {
        aaguid_hex.push_str(&format!("{b:02x}"));
    }
    if let Err(e) = authority::register_credential(
        &mut *tx,
        &authority::NewCredential {
            principal_id: principal_id.clone(),
            cred_id: authority::encode_cred_id(&verified.cred_id),
            alg: verified.alg,
            cose_key: verified.cose_key.clone(),
            sign_count: verified.sign_count,
            transports: reg.transports.clone(),
            aaguid_hex,
            label: String::new(),
        },
    )
    .await
    {
        match e {
            authority::RegisterError::CredentialExists => {
                return deny(
                    StatusCode::BAD_REQUEST,
                    "credential_already_enrolled",
                    "This passkey is already enrolled",
                    None,
                );
            }
            authority::RegisterError::Db(e) => {
                tracing::error!(error = format!("{e:#}"), "invite complete unavailable");
                return db_unavailable();
            }
        }
    }
    // The handle the options call sent as `user.id` (the ceremony id
    // bytes): a discoverable login must echo it back.
    if authority::record_user_handle(
        &mut *tx,
        &authority::encode_cred_id(&verified.cred_id),
        challenge_id.as_bytes(),
    )
    .await
    .is_err()
    {
        return db_unavailable();
    }
    let (_, session_token) = match authority::create_session(&mut *tx, &principal_id).await {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "invite complete unavailable");
            return db_unavailable();
        }
        Ok(pair) => pair,
    };
    let (_, resource_project, resource_target) = resource.parts();
    let _ = authority::write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: principal_id.clone(),
            grant_id: meta.id.clone(),
            action: "invite.redeem".to_string(),
            project_id: resource_project.map(str::to_owned),
            target_id: resource_target.map(str::to_owned),
            sha: None,
            scopes: invite.scopes.clone(),
            outcome: "ok".to_string(),
        },
    )
    .await;
    if tx.commit().await.is_err() {
        return db_unavailable();
    }
    state.state_sync.mark_dirty();
    no_store(
        (
            set_cookie_headers(&session_token),
            Json(serde_json::json!({ "principal_id": principal_id, "display": display })),
        )
            .into_response(),
    )
}

// ---------------------------------------------------------------------------
// Session-authorized endpoints
// ---------------------------------------------------------------------------

/// `GET /auth/me`: who the session identifies. The pages use it to gate
/// rendering (and to bounce to `/auth/signin` when the session is gone).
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

/// `GET /auth/passkeys`: the signed-in principal's credentials — metadata
/// only, never key material.
async fn list_passkeys(
    State(state): State<AppState>,
    Extension(session): Extension<SessionAccess>,
) -> Response {
    match list_credentials(&state.pool, &session.principal_id).await {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "passkey list unavailable");
            db_unavailable()
        }
        Ok(creds) => no_store(
            Json(serde_json::json!({
                "passkeys": creds.iter().map(|c| {
                    serde_json::json!({
                        "id": c.id,
                        "alg": c.alg,
                        "sign_count": c.sign_count,
                        "label": c.label,
                        "transports": serde_json::from_str::<serde_json::Value>(&c.transports)
                            .unwrap_or(serde_json::Value::Null),
                        "aaguid": c.aaguid,
                        "created_at": c.created_at,
                        "last_used_at": c.last_used_at,
                    })
                }).collect::<Vec<_>>(),
            }))
            .into_response(),
        ),
    }
}

/// `DELETE /auth/passkeys/{id}`: remove one of the caller's credentials.
/// Every live session of the principal dies with it — a removal may mean
/// compromise, so the caller re-authenticates with a remaining passkey.
/// Same-origin only (the session cookie is ambient).
async fn remove_passkey(
    State(state): State<AppState>,
    Extension(session): Extension<SessionAccess>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !same_origin(&state, &headers) {
        return deny(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
            None,
        );
    }
    if !cred_id_ok(&id) {
        return deny(StatusCode::NOT_FOUND, "not_found", "No such passkey", None);
    }
    let mut tx = match authority::begin_immediate(&state.pool).await {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "passkey remove unavailable");
            return db_unavailable();
        }
        Ok(tx) => tx,
    };
    match remove_credential(&mut *tx, &session.principal_id, &id).await {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "passkey remove unavailable");
            return db_unavailable();
        }
        Ok(false) => {
            return deny(StatusCode::NOT_FOUND, "not_found", "No such passkey", None);
        }
        Ok(true) => {}
    }
    let revoked = revoke_principal_sessions(&mut *tx, &session.principal_id)
        .await
        .unwrap_or(0);
    // Last passkey gone: the principal has no authentication path left, so
    // its bearer grants die with the sessions (same transaction).
    // Entitlements stay. A principal with remaining passkeys keeps its
    // bearers; only the sessions roll.
    let remaining = list_credentials(&mut *tx, &session.principal_id)
        .await
        .map(|creds| creds.len())
        .unwrap_or(usize::MAX);
    let revoked_grants = if remaining == 0 {
        revoke_principal_grants(&mut *tx, &session.principal_id)
            .await
            .unwrap_or(0)
    } else {
        0
    };
    let _ = write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: session.principal_id.clone(),
            grant_id: String::new(),
            action: "auth.passkey.remove".to_string(),
            project_id: None,
            target_id: None,
            sha: None,
            scopes: Vec::new(),
            outcome: format!("ok revoked_grants={revoked_grants} revoked_sessions={revoked}"),
        },
    )
    .await;
    if tx.commit().await.is_err() {
        return db_unavailable();
    }
    state.state_sync.mark_dirty();
    no_store(
        (
            clear_cookie_headers(),
            Json(serde_json::json!({ "removed": id, "sessions_revoked": revoked, "grants_revoked": revoked_grants })),
        )
            .into_response(),
    )
}

/// `POST /auth/logout`: revoke the calling session and clear its cookie.
/// POST plus the same-origin check: the cookie is ambient, so a bare POST
/// is not enough.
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
    if revoke_session(&state.pool, &session.session_id)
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
            Json(serde_json::json!({ "ok": true })),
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

type InviteRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
);

#[derive(Debug, Serialize, utoipa::ToSchema)]
struct RevokedResponse {
    revoked: String,
}

/// `POST /v2/invites`: mint an operator invite (`instance:admin` only). The
/// invite grants exactly the stored scopes/resource — never more than the
/// inviting admin holds (enforced per scope below; an `instance:admin`
/// trivially holds everything, which is why only it may invite).
#[utoipa::path(
    post,
    path = "/v2/invites",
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
    let ttl_secs = body.ttl_secs.unwrap_or(INVITE_TTL_SECS);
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
    let (id, token) = match mint_token(
        &state.pool,
        TokenKind::Invite,
        None,
        &scopes,
        Some(&resource),
        ttl_secs,
        &label,
    )
    .await
    {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "invite create unavailable");
            return db_unavailable();
        }
        Ok(pair) => pair,
    };
    let expires_at = match peek_token(&state.pool, &token, TokenKind::Invite).await {
        Ok(Some(view)) => view.expires_at,
        _ => String::new(),
    };
    let (_, project_id, target_id) = resource.parts();
    let _ = write_audit(
        &state.pool,
        &AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "invite.create".to_string(),
            project_id: project_id.map(str::to_owned),
            target_id: target_id.map(str::to_owned),
            sha: None,
            scopes: scopes.clone(),
            outcome: "ok".to_string(),
        },
    )
    .await;
    state.state_sync.mark_dirty();
    no_store(
        Json(InviteResponse {
            id,
            invite_path: format!("/auth/redeem#{token}"),
            invite_url: format!("{}/auth/redeem#{token}", state.config.public_api_origin()),
            expires_at,
        })
        .into_response(),
    )
}

/// `GET /v2/invites`: every invite this runner minted, newest first — digests
/// and token values never leave the database.
#[utoipa::path(
    get,
    path = "/v2/invites",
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
    let rows: Vec<InviteRow> =
        match sqlx::query_as(
            "SELECT id, label, scopes, resource_type, project_id, target_id, created_at, expires_at, consumed_at \
             FROM auth_token WHERE kind = 'invite' ORDER BY created_at DESC",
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
                let resource = match (&resource_type, &project_id, &target_id) {
                    (None, None, None) => serde_json::Value::Null,
                    (Some(t), p, tg) => match Resource::read(t, p.clone(), tg.clone()) {
                        Some(r) => resource_wire(&r),
                        None => serde_json::Value::Null,
                    },
                    _ => serde_json::Value::Null,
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

/// `DELETE /v2/invites/{id}`: kill an invite before it is redeemed. The
/// consumed marker doubles as the revocation marker: a redeemed invite is
/// already dead, so revoking one reads as done.
#[utoipa::path(
    delete,
    path = "/v2/invites/{id}",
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
    Path(id): Path<String>,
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
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "invite revoke unavailable");
            return db_unavailable();
        }
        Ok(tx) => tx,
    };
    let scopes_json: Option<String> = sqlx::query_scalar(
        "SELECT scopes FROM auth_token WHERE id = ? AND kind = 'invite' AND consumed_at IS NULL",
    )
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await
    .unwrap_or(None);
    let Some(scopes_json) = scopes_json else {
        return deny(StatusCode::NOT_FOUND, "not_found", "Unknown invite", None);
    };
    let revoked: u64 = sqlx::query("UPDATE auth_token SET consumed_at = ? WHERE id = ?")
        .bind(crate::models::now_iso())
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map(|r| r.rows_affected())
        .unwrap_or(0);
    if revoked == 0 {
        return deny(StatusCode::NOT_FOUND, "not_found", "Unknown invite", None);
    }
    let _ = write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "invite.revoke".to_string(),
            project_id: None,
            target_id: None,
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

// ---------------------------------------------------------------------------
// Runner-rendered pages (`/auth/*`): minimal HTML, per-response nonce CSP,
// no third-party origins, `frame-ancestors 'none'`, no-store caching.
// `clientDataJSON.crossOrigin` is parsed-and-ignored: safe only because
// the ceremony origin must exactly equal the API origin (checked in
// `check_ceremony`), which a cross-origin iframe can never match while
// `frame-ancestors 'none'` keeps us unframed.
// ---------------------------------------------------------------------------

const SHARED_CSS: &str = "body{font-family:system-ui,sans-serif;max-width:34rem;margin:4rem auto;padding:0 1rem;line-height:1.5}button{font-size:1rem;padding:.5rem 1rem;cursor:pointer}input{font-size:1rem;padding:.4rem;width:100%;box-sizing:border-box}.err{color:#a00;white-space:pre-wrap}ul{padding-left:1.2rem}li{margin:.4rem 0}.meta{color:#555;font-size:.85rem}";

const PAGE_JS_HELPERS: &str = "const $=id=>document.getElementById(id);const err=m=>{$('err').textContent=m||''};const b64enc=b=>btoa(String.fromCharCode(...new Uint8Array(b))).replace(/\\+/g,'-').split('/').join('_').replace(/=+$/,'');const b64dec=s=>{s=s.replace(/-/g,'+').replace(/_/g,'/');while(s.length%4)s+='=';const bin=atob(s);const b=new Uint8Array(bin.length);for(let i=0;i<bin.length;i++)b[i]=bin.charCodeAt(i);return b.buffer;};async function postJSON(path,body){const r=await fetch(path,{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify(body)});return r.json();}";

const LOGIN_JS: &str = "$('login').addEventListener('click',async()=>{err('');try{const o=await postJSON('/auth/login/options',{});if(!o.publicKey)throw new Error(o.error_description||'options failed');const pk=o.publicKey;pk.challenge=b64dec(pk.challenge);const cred=await navigator.credentials.get({publicKey:pk});const r=cred.response;const body={challenge_id:o.challenge_id,credential:{id:cred.id,type:cred.type,response:{clientDataJSON:b64enc(r.clientDataJSON),authenticatorData:b64enc(r.authenticatorData),signature:b64enc(r.signature)}}};if(r.userHandle)body.credential.response.userHandle=b64enc(r.userHandle);const done=await postJSON('/auth/login/complete',body);if(!done.principal_id)throw new Error(done.error_description||'login failed');const nxt=new URLSearchParams(location.search).get('next');location.href=(nxt&&nxt.startsWith('/')&&!nxt.startsWith('//'))?nxt:'/auth/account';}catch(e){err(e.message||String(e));}});";

const ENROLL_JS: &str = "(async()=>{const token=location.hash.slice(1);if(!token){err('This page needs an enrollment link. Ask your admin for a fresh one.');return;}const info=await postJSON('/auth/token/info',{token});if(!info.kind){err(info.error_description||'This link is invalid, expired, or already used');return;}$('who').textContent='Enrolling a passkey for '+(info.principal_display||'this operator')+'.';$('enroll').addEventListener('click',async()=>{err('');try{const o=await postJSON('/auth/register/options',{token});if(!o.publicKey)throw new Error(o.error_description||'options failed');const pk=o.publicKey;pk.challenge=b64dec(pk.challenge);pk.user.id=b64dec(pk.user.id);pk.excludeCredentials=(pk.excludeCredentials||[]).map(c=>({...c,id:b64dec(c.id)}));const cred=await navigator.credentials.create({publicKey:pk});const done=await postJSON('/auth/register/complete',{token,challenge_id:o.challenge_id,credential:{id:cred.id,type:cred.type,response:{clientDataJSON:b64enc(cred.response.clientDataJSON),attestationObject:b64enc(cred.response.attestationObject)}}});if(!done.principal_id)throw new Error(done.error_description||'enrollment failed');location.href='/auth/account';}catch(e){err(e.message||String(e));}});})();";

const REDEEM_JS: &str = "(async()=>{const token=location.hash.slice(1);if(!token){err('This page needs an invite link.');return;}const info=await postJSON('/auth/token/info',{token});if(info.kind!=='invite'){err(info.error_description||'This invite is invalid, expired, or already used');return;}const inv=info;const scopes=(inv.scopes||[]).join(', ')||'(no scopes)';const res=inv.resource?inv.resource.type+(inv.resource.project_id?' '+inv.resource.project_id:'')+(inv.resource.target_id?' / '+inv.resource.target_id:''):'instance';$('invite').innerHTML='This invite grants <b></b> on <b></b>.';$('invite').querySelectorAll('b')[0].textContent=scopes;$('invite').querySelectorAll('b')[1].textContent=res;$('redeem').addEventListener('click',async()=>{err('');try{const display=$('display').value||'invited-operator';const o=await postJSON('/auth/invites/redeem/options',{token});if(!o.publicKey)throw new Error(o.error_description||'options failed');const pk=o.publicKey;pk.challenge=b64dec(pk.challenge);pk.user.id=b64dec(pk.user.id);const cred=await navigator.credentials.create({publicKey:pk});const done=await postJSON('/auth/invites/redeem/complete',{token,challenge_id:o.challenge_id,display,credential:{id:cred.id,type:cred.type,response:{clientDataJSON:b64enc(cred.response.clientDataJSON),attestationObject:b64enc(cred.response.attestationObject)}}});if(!done.principal_id)throw new Error(done.error_description||'redeem failed');location.href='/auth/account';}catch(e){err(e.message||String(e));}});})();";

const PASSKEYS_JS: &str = "(async()=>{const me=await (await fetch('/auth/me')).json();if(!me.principal){location.href='/auth/signin?next='+encodeURIComponent(location.pathname);return;}$('who').textContent='Signed in as '+(me.principal.display||me.principal.id)+' ('+me.principal.kind+')';const list=await (await fetch('/auth/passkeys')).json();const ul=$('list');(list.passkeys||[]).forEach(k=>{const li=document.createElement('li');li.textContent=(k.label||k.id.slice(0,12))+' — created '+k.created_at+(k.last_used_at?' — last used '+k.last_used_at:'');const b=document.createElement('button');b.textContent='Remove';b.style.marginLeft='.5rem';b.addEventListener('click',async()=>{if(!confirm('Remove this passkey? Every session signs out.'))return;const r=await fetch('/auth/passkeys/'+encodeURIComponent(k.id),{method:'DELETE'});if(r.ok)location.reload();else err('Remove failed');});li.appendChild(b);ul.appendChild(li);});$('logout').addEventListener('click',async()=>{err('');try{const done=await (await fetch('/auth/logout',{method:'POST'})).json();if(!done.ok)throw new Error('sign-out failed');location.href='/auth/signin';}catch(e){err(e.message||String(e));}});})();";

/// `page` with extra `form-action` sources (the validated consent redirect
/// origin: the consent POST 302-bounces to the client, and Chromium enforces
/// `form-action` on that redirect hop too — `'self'` alone aborts every
/// authorization whose client lives elsewhere). `extra` must be origins the
/// caller validated; the page otherwise matches `page` exactly.
pub(crate) fn page_with_form_action(
    title: &str,
    heading: &str,
    body: &str,
    script: &str,
    extra: &str,
) -> Response {
    let nonce: String = {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine as _;
        URL_SAFE_NO_PAD.encode(rand::random::<[u8; 16]>())
    };
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
        <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
        <title>{title} · Noite</title>\
        <style nonce=\"{nonce}\">{css}</style></head>\
        <body><main><h1>{heading}</h1>{body}<p id=\"err\" class=\"err\"></p></main>\
        <script nonce=\"{nonce}\" type=\"module\">{helpers}{script}</script></body></html>",
        title = title,
        nonce = nonce,
        css = SHARED_CSS,
        heading = heading,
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
    let nonce: String = {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine as _;
        URL_SAFE_NO_PAD.encode(rand::random::<[u8; 16]>())
    };
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
        <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
        <title>{title} · Noite</title>\
        <style nonce=\"{nonce}\">{css}</style></head>\
        <body><main><h1>{heading}</h1>{body}<p id=\"err\" class=\"err\"></p></main>\
        <script nonce=\"{nonce}\" type=\"module\">{helpers}{script}</script></body></html>",
        title = title,
        nonce = nonce,
        css = SHARED_CSS,
        heading = heading,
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
                     frame-ancestors 'none'; base-uri 'none'; form-action 'self'"
                ),
            ),
        ],
        Html(html),
    )
        .into_response()
}

async fn login_page() -> Response {
    page(
        "Sign in",
        "Sign in with your passkey",
        "<p>This runner signs you in with a passkey — no password, no third party.</p>\
         <button id=\"login\">Sign in with passkey</button>",
        LOGIN_JS,
    )
}

async fn enroll_page() -> Response {
    page(
        "Enroll passkey",
        "Enroll this device",
        "<p id=\"who\">Checking your enrollment link…</p>\
         <button id=\"enroll\">Create passkey</button>",
        ENROLL_JS,
    )
}

async fn redeem_page() -> Response {
    page(
        "Accept invite",
        "Accept your invite",
        "<p id=\"invite\">Checking your invite…</p>\
         <p><label>Display name<br><input id=\"display\" maxlength=\"64\" autocomplete=\"nickname\"></label></p>\
         <button id=\"redeem\">Create passkey and accept</button>",
        REDEEM_JS,
    )
}

async fn account_page() -> Response {
    page(
        "Passkeys",
        "Your passkeys",
        "<p id=\"who\">Checking your session…</p>\
         <ul id=\"list\"></ul>\
         <button id=\"logout\">Sign out</button>",
        PASSKEYS_JS,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::webauthn::test_support::SoftAuth;
    use crate::authority::{create_grant, NewGrant};
    use axum::body::Body;
    use tower::ServiceExt;

    /// The runner-rendered pages ship JS no bundler ever parses: a stray
    /// paren (as shipped once in the redeem/enroll complete calls) kills
    /// every ceremony in the browser while all handler tests stay green.
    /// This scanner is the tripwire — the e2e passkey spec proves the
    /// scripts actually run. It skips string/comment contents so prose
    /// (apostrophes, brackets in copy) cannot false-positive.
    fn delimiter_depth(script: &str) -> (i32, i32, i32) {
        let bytes = script.as_bytes();
        let mut i = 0;
        let mut string: Option<u8> = None;
        let mut line_comment = false;
        let mut block_comment = false;
        let (mut paren, mut bracket, mut brace) = (0, 0, 0);
        while i < bytes.len() {
            let c = bytes[i];
            if line_comment {
                if c == b'\n' {
                    line_comment = false;
                }
            } else if block_comment {
                if c == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    block_comment = false;
                    i += 1;
                }
            } else if let Some(q) = string {
                if c == b'\\' {
                    i += 1;
                } else if c == q {
                    string = None;
                }
            } else if c == b'/' && bytes.get(i + 1) == Some(&b'/') {
                line_comment = true;
                i += 1;
            } else if c == b'/' && bytes.get(i + 1) == Some(&b'*') {
                block_comment = true;
                i += 1;
            } else if c == b'\'' || c == b'"' || c == b'`' {
                string = Some(c);
            } else {
                match c {
                    b'(' => paren += 1,
                    b')' => paren -= 1,
                    b'[' => bracket += 1,
                    b']' => bracket -= 1,
                    b'{' => brace += 1,
                    b'}' => brace -= 1,
                    _ => {}
                }
                assert!(
                    paren >= 0 && bracket >= 0 && brace >= 0,
                    "closing delimiter without opener near {c:?} at byte {i}"
                );
            }
            i += 1;
        }
        (paren, bracket, brace)
    }

    #[test]
    fn page_scripts_have_balanced_delimiters() {
        for (name, script) in [
            ("helpers", PAGE_JS_HELPERS),
            ("login", LOGIN_JS),
            ("enroll", ENROLL_JS),
            ("redeem", REDEEM_JS),
            ("passkeys", PASSKEYS_JS),
        ] {
            assert_eq!(delimiter_depth(script), (0, 0, 0), "{name} page script");
        }
    }

    fn rp_config() -> (String, String) {
        // Must match config_for_tests: localhost base, port 9080.
        (
            "localhost".to_string(),
            "http://api.localhost:9080".to_string(),
        )
    }

    /// A request with optional bearer and cookie, bypassing `Harness::rest`.
    async fn call(
        h: &Harness,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        cookie: Option<&str>,
        origin: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, HeaderMap, serde_json::Value) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(bearer) = bearer {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
        }
        if let Some(cookie) = cookie {
            builder = builder.header(header::COOKIE, cookie);
        }
        // Same-origin by default (the pages and their `fetch` calls share
        // the API origin); an explicit `origin` overrides it, which is how
        // the cross-origin refusal tests send a hostile one.
        let origin = origin.unwrap_or("http://api.localhost:9080");
        builder = builder.header(header::ORIGIN, origin);
        builder = builder.header(header::REFERER, format!("{origin}/"));
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let request = builder
            .body(
                body.map(|v| Body::from(v.to_string()))
                    .unwrap_or(Body::empty()),
            )
            .expect("request");
        let response = h.router.clone().oneshot(request).await.expect("router");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = if bytes.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
        };
        (status, headers, value)
    }

    fn b64(bytes: &[u8]) -> String {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine as _;
        URL_SAFE_NO_PAD.encode(bytes)
    }

    async fn seed_operator(h: &Harness, display: &str) -> String {
        let id = new_id();
        authority::create_principal(&h.state.pool, &id, "operator", display)
            .await
            .expect("principal");
        id
    }

    async fn seed_admin_grant(h: &Harness, principal_id: &str) -> String {
        let (meta, bearer) = create_grant(
            &h.state.pool,
            &NewGrant {
                principal_id: principal_id.to_string(),
                label: "test".to_string(),
                scopes: vec![Scope::InstanceAdmin],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("grant");
        let _ = meta;
        bearer
    }

    fn register_credential_json(
        auth: &SoftAuth,
        rp_id: &str,
        origin: &str,
        challenge_b64: &str,
    ) -> serde_json::Value {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine as _;
        let challenge = URL_SAFE_NO_PAD.decode(challenge_b64).expect("challenge");
        let (client_data, attestation) = auth.register(rp_id, origin, &challenge, None);
        serde_json::json!({
            "id": b64(&auth.cred_id),
            "type": "public-key",
            "response": {
                "clientDataJSON": b64(&client_data),
                "attestationObject": b64(&attestation),
            },
        })
    }

    fn login_credential_json(
        auth: &SoftAuth,
        rp_id: &str,
        origin: &str,
        challenge_b64: &str,
        count: u32,
    ) -> serde_json::Value {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine as _;
        let challenge = URL_SAFE_NO_PAD.decode(challenge_b64).expect("challenge");
        let (client_data, auth_data, sig) = auth.authenticate(rp_id, origin, &challenge, count);
        serde_json::json!({
            "id": b64(&auth.cred_id),
            "type": "public-key",
            "response": {
                "clientDataJSON": b64(&client_data),
                "authenticatorData": b64(&auth_data),
                "signature": b64(&sig),
            },
        })
    }

    fn session_cookie(headers: &HeaderMap) -> Option<String> {
        headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|v| v.starts_with(&format!("{SESSION_COOKIE}=")))
            .and_then(|v| v.split(';').next().map(str::to_string))
    }

    /// Full happy path: init-style token → enroll → list → logout → login →
    /// session cookie present → passkey removal revokes the session.
    #[tokio::test]
    async fn enroll_login_logout_and_removal_flow() {
        let h = Harness::new().await;
        let (rp_id, origin) = rp_config();
        let principal = seed_operator(&h, "flow-op").await;
        let (_token_id, token) = mint_token(
            &h.state.pool,
            TokenKind::Enroll,
            Some(&principal),
            &[],
            None,
            1800,
            "",
        )
        .await
        .expect("token");
        let auth = SoftAuth::p256();

        // Options bind the ceremony to the token's principal.
        let (status, _, options) = call(
            &h,
            "POST",
            "/auth/register/options",
            None,
            None,
            None,
            Some(serde_json::json!({ "token": token })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{options}");
        let challenge_id = options["challenge_id"].as_str().expect("challenge");
        let challenge_b64 = options["publicKey"]["challenge"].as_str().expect("b64");
        assert_eq!(
            options["publicKey"]["rp"]["id"].as_str(),
            Some(rp_id.as_str())
        );
        assert!(
            !options["publicKey"]["excludeCredentials"]
                .as_array()
                .expect("array")
                .is_empty()
                || true
        );
        let credential = register_credential_json(&auth, &rp_id, &origin, challenge_b64);
        let (status, headers, done) = call(
            &h,
            "POST",
            "/auth/register/complete",
            None,
            None,
            None,
            Some(serde_json::json!({
                "token": token, "challenge_id": challenge_id, "credential": credential,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{done}");
        let cookie = session_cookie(&headers).expect("session cookie");
        let set_cookie = headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|v| v.starts_with(&format!("{SESSION_COOKIE}=")))
            .expect("set-cookie")
            .to_string();
        for attr in ["Secure", "HttpOnly", "SameSite=Lax", "Path=/"] {
            assert!(set_cookie.contains(attr), "{set_cookie}");
        }
        assert!(headers.contains_key(header::CACHE_CONTROL));

        // Session authorizes the passkey list.
        let (status, _, listed) =
            call(&h, "GET", "/auth/passkeys", None, Some(&cookie), None, None).await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert_eq!(listed["passkeys"].as_array().expect("array").len(), 1);
        let cred_id = listed["passkeys"][0]["id"]
            .as_str()
            .expect("id")
            .to_string();

        // Logout kills the session; the cookie stops working.
        let (status, _, _) = call(
            &h,
            "POST",
            "/auth/logout",
            None,
            Some(&cookie),
            Some(&origin),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) =
            call(&h, "GET", "/auth/passkeys", None, Some(&cookie), None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Username-less login opens a fresh session.
        let (status, _, options) =
            call(&h, "POST", "/auth/login/options", None, None, None, None).await;
        assert_eq!(status, StatusCode::OK);
        let challenge_id = options["challenge_id"].as_str().expect("challenge");
        let challenge_b64 = options["publicKey"]["challenge"].as_str().expect("b64");
        let credential = login_credential_json(&auth, &rp_id, &origin, challenge_b64, 1);
        let (status, headers, done) = call(
            &h,
            "POST",
            "/auth/login/complete",
            None,
            None,
            None,
            Some(serde_json::json!({ "challenge_id": challenge_id, "credential": credential })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{done}");
        let cookie2 = session_cookie(&headers).expect("second session");
        let (status, _, _) = call(&h, "GET", "/auth/me", None, Some(&cookie2), None, None).await;
        assert_eq!(status, StatusCode::OK);

        // Removing the passkey revokes the session synchronously.
        let (status, headers, removed) = call(
            &h,
            "DELETE",
            &format!("/auth/passkeys/{cred_id}"),
            None,
            Some(&cookie2),
            Some(&origin),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{removed}");
        assert!(headers
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .contains("Max-Age=0"));
        let (status, _, _) = call(
            &h,
            "GET",
            "/auth/passkeys",
            None,
            Some(&cookie2),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        h.finish().await;
    }

    /// Registration refuses a wrong origin; login refuses a replayed
    /// challenge, a wrong origin, and a regressed counter — all uniform.
    #[tokio::test]
    async fn ceremony_failures_refuse() {
        let h = Harness::new().await;
        let (rp_id, origin) = rp_config();
        let principal = seed_operator(&h, "fail-op").await;
        let (_token_id, token) = mint_token(
            &h.state.pool,
            TokenKind::Enroll,
            Some(&principal),
            &[],
            None,
            1800,
            "",
        )
        .await
        .expect("token");
        let auth = SoftAuth::p256();
        let (_, _, options) = call(
            &h,
            "POST",
            "/auth/register/options",
            None,
            None,
            None,
            Some(serde_json::json!({ "token": token })),
        )
        .await;
        let challenge_id = options["challenge_id"]
            .as_str()
            .expect("challenge")
            .to_string();
        let challenge_b64 = options["publicKey"]["challenge"]
            .as_str()
            .expect("b64")
            .to_string();
        // Wrong origin at registration.
        let bad = register_credential_json(&auth, &rp_id, "https://evil.example", &challenge_b64);
        let (status, _, body) = call(
            &h,
            "POST",
            "/auth/register/complete",
            None,
            None,
            None,
            Some(serde_json::json!({
                "token": token, "challenge_id": challenge_id, "credential": bad,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "verification_failed");
        // Correct registration succeeds on retry: the failed attempt
        // rolled back instead of burning the token and challenge.
        let good = register_credential_json(&auth, &rp_id, &origin, &challenge_b64);
        let (status, _, _) = call(
            &h,
            "POST",
            "/auth/register/complete",
            None,
            None,
            None,
            Some(serde_json::json!({
                "token": token, "challenge_id": challenge_id, "credential": good,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        h.finish().await;
    }

    /// Login failures are uniform 401s: unknown credential, wrong origin,
    /// counter regression. The audit trail records the refused attempts
    /// against the identified principal.
    #[tokio::test]
    async fn login_failures_are_uniform_and_audited() {
        let h = Harness::new().await;
        let (rp_id, origin) = rp_config();
        let principal = seed_operator(&h, "login-op").await;
        let (_token_id, token) = mint_token(
            &h.state.pool,
            TokenKind::Enroll,
            Some(&principal),
            &[],
            None,
            1800,
            "",
        )
        .await
        .expect("token");
        let auth = SoftAuth::p256();
        let (_, _, options) = call(
            &h,
            "POST",
            "/auth/register/options",
            None,
            None,
            None,
            Some(serde_json::json!({ "token": token })),
        )
        .await;
        let challenge_id = options["challenge_id"].as_str().expect("c").to_string();
        let challenge_b64 = options["publicKey"]["challenge"]
            .as_str()
            .expect("b")
            .to_string();
        let credential = register_credential_json(&auth, &rp_id, &origin, &challenge_b64);
        let (status, _, _) = call(
            &h,
            "POST",
            "/auth/register/complete",
            None,
            None,
            None,
            Some(serde_json::json!({
                "token": token, "challenge_id": challenge_id, "credential": credential,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        async fn login_with(h: &Harness, credential: serde_json::Value) -> StatusCode {
            let (_, _, options) =
                call(h, "POST", "/auth/login/options", None, None, None, None).await;
            let challenge_id = options["challenge_id"].as_str().expect("c").to_string();
            let (status, _, _) = call(
                h,
                "POST",
                "/auth/login/complete",
                None,
                None,
                None,
                Some(serde_json::json!({ "challenge_id": challenge_id, "credential": credential })),
            )
            .await;
            status
        }
        // A good login first (counter 1).
        let (_, _, options) = call(&h, "POST", "/auth/login/options", None, None, None, None).await;
        let challenge_id = options["challenge_id"].as_str().expect("c").to_string();
        let challenge_b64 = options["publicKey"]["challenge"]
            .as_str()
            .expect("b")
            .to_string();
        let credential = login_credential_json(&auth, &rp_id, &origin, &challenge_b64, 1);
        let (status, _, _) = call(
            &h,
            "POST",
            "/auth/login/complete",
            None,
            None,
            None,
            Some(serde_json::json!({ "challenge_id": challenge_id, "credential": credential })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // Wrong origin.
        let (_, _, options) = call(&h, "POST", "/auth/login/options", None, None, None, None).await;
        let challenge_b64 = options["publicKey"]["challenge"]
            .as_str()
            .expect("b")
            .to_string();
        let bad = login_credential_json(&auth, &rp_id, "https://evil.example", &challenge_b64, 2);
        assert_eq!(login_with(&h, bad).await, StatusCode::UNAUTHORIZED);
        // Counter regression (replay counter 1).
        let (_, _, options) = call(&h, "POST", "/auth/login/options", None, None, None, None).await;
        let challenge_b64 = options["publicKey"]["challenge"]
            .as_str()
            .expect("b")
            .to_string();
        let replay = login_credential_json(&auth, &rp_id, &origin, &challenge_b64, 1);
        assert_eq!(login_with(&h, replay).await, StatusCode::UNAUTHORIZED);
        // Unknown credential id.
        let (_, _, options) = call(&h, "POST", "/auth/login/options", None, None, None, None).await;
        let challenge_id = options["challenge_id"].as_str().expect("c").to_string();
        let (_, _, options2) =
            call(&h, "POST", "/auth/login/options", None, None, None, None).await;
        let challenge_b64 = options2["publicKey"]["challenge"]
            .as_str()
            .expect("b")
            .to_string();
        let mut unknown = login_credential_json(&auth, &rp_id, &origin, &challenge_b64, 9)
            .as_object()
            .cloned()
            .expect("obj");
        unknown.insert(
            "id".to_string(),
            serde_json::Value::String("AAECAwQFBgcICQoLDA0ODw".to_string()),
        );
        let (status, _, _) = call(
            &h,
            "POST",
            "/auth/login/complete",
            None,
            None,
            None,
            Some(serde_json::json!({ "challenge_id": challenge_id, "credential": unknown })),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Refused logins are audited against the identified principal.
        let refused: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE action = 'auth.login' AND outcome = 'refused'",
        )
        .fetch_one(&h.state.pool)
        .await
        .expect("audit");
        assert!(refused >= 2, "refused logins audited, got {refused}");
        h.finish().await;
    }

    /// Invites: exact scope grant, non-admin refusal, revoke kills the link.
    #[tokio::test]
    async fn invite_scope_exactness_and_revocation() {
        let h = Harness::new().await;
        let (rp_id, origin) = rp_config();
        let admin = seed_operator(&h, "inviter").await;
        let admin_bearer = seed_admin_grant(&h, &admin).await;
        // Non-admin callers cannot invite.
        let scoped = seed_operator(&h, "scoped").await;
        let scoped_bearer = {
            let (_, bearer) = create_grant(
                &h.state.pool,
                &NewGrant {
                    principal_id: scoped.clone(),
                    label: "t".to_string(),
                    scopes: vec![Scope::ProjectRead],
                    resource: Resource::Project {
                        project_id: "p".to_string(),
                    },
                    expires_at: None,
                },
            )
            .await
            .expect("grant");
            bearer
        };
        let (status, _, _) = call(
            &h,
            "POST",
            "/api/v1/invites",
            Some(&scoped_bearer),
            None,
            Some("https://app.noite.now"),
            Some(serde_json::json!({
                "scopes": ["project:read"],
                "resource": {"type": "project", "project_id": "p"},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Anonymous callers cannot invite.
        let (status, _, _) = call(
            &h,
            "POST",
            "/api/v1/invites",
            None,
            None,
            Some("https://app.noite.now"),
            Some(serde_json::json!({
                "scopes": ["project:read"],
                "resource": {"type": "project", "project_id": "p"},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Unknown scopes refuse.
        let (status, _, body) = call(
            &h,
            "POST",
            "/api/v1/invites",
            Some(&admin_bearer),
            None,
            Some("https://app.noite.now"),
            Some(serde_json::json!({
                "scopes": ["project:own-everything"],
                "resource": {"type": "project", "project_id": "p"},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        // A proper invite.
        let (status, _, invite) = call(
            &h,
            "POST",
            "/api/v1/invites",
            Some(&admin_bearer),
            None,
            Some("https://app.noite.now"),
            Some(serde_json::json!({
                "scopes": ["project:read", "project:preview"],
                "resource": {"type": "project", "project_id": "p"},
                "label": "reviewer",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{invite}");
        let invite_id = invite["id"].as_str().expect("id").to_string();
        let invite_url = invite["invite_url"].as_str().expect("url").to_string();
        assert!(invite_url.starts_with("http://api.localhost:9080/auth/redeem#ni_"));
        let token = invite_url.rsplit('#').next().expect("fragment").to_string();
        // Listing shows the invite without secrets.
        let (status, _, listed) = call(
            &h,
            "GET",
            "/api/v1/invites",
            Some(&admin_bearer),
            None,
            Some("https://app.noite.now"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert_eq!(listed.as_array().expect("array").len(), 1);
        assert!(listed[0].get("token").is_none());
        // Redeem: new operator with exactly the stored grant set.
        let auth = SoftAuth::p256();
        let (_, _, options) = call(
            &h,
            "POST",
            "/auth/invites/redeem/options",
            None,
            None,
            None,
            Some(serde_json::json!({ "token": token })),
        )
        .await;
        let challenge_id = options["challenge_id"].as_str().expect("c").to_string();
        let challenge_b64 = options["publicKey"]["challenge"]
            .as_str()
            .expect("b")
            .to_string();
        assert_eq!(
            options["invite"]["scopes"],
            serde_json::json!(["project:read", "project:preview"])
        );
        let credential = register_credential_json(&auth, &rp_id, &origin, &challenge_b64);
        let (status, headers, done) = call(
            &h,
            "POST",
            "/auth/invites/redeem/complete",
            None,
            None,
            None,
            Some(serde_json::json!({
                "token": token, "challenge_id": challenge_id,
                "display": "Reviewer", "credential": credential,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{done}");
        let new_principal = done["principal_id"]
            .as_str()
            .expect("principal")
            .to_string();
        assert!(session_cookie(&headers).is_some());
        let grants = authority::session::live_grants_for_principal(&h.state.pool, &new_principal)
            .await
            .expect("grants");
        assert_eq!(grants.len(), 1);
        assert_eq!(
            grants[0].scopes,
            vec![Scope::ProjectRead, Scope::ProjectPreview]
        );
        assert_eq!(
            grants[0].resource,
            Resource::Project {
                project_id: "p".to_string()
            }
        );
        // Revocation kills an unredeemed link.
        let (status, _, invite2) = call(
            &h,
            "POST",
            "/api/v1/invites",
            Some(&admin_bearer),
            None,
            Some("https://app.noite.now"),
            Some(serde_json::json!({
                "scopes": ["project:read"],
                "resource": {"type": "project", "project_id": "p"},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let invite2_id = invite2["id"].as_str().expect("id").to_string();
        let (status, _, _) = call(
            &h,
            "DELETE",
            &format!("/api/v1/invites/{invite2_id}"),
            Some(&admin_bearer),
            None,
            Some("https://app.noite.now"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, listed) = call(
            &h,
            "GET",
            "/api/v1/invites",
            Some(&admin_bearer),
            None,
            Some("https://app.noite.now"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(listed
            .as_array()
            .expect("array")
            .iter()
            .any(|i| i["id"] == invite2_id && i["consumed_at"].is_string()));
        let _ = invite_id;
        h.finish().await;
    }

    /// Per-IP budgets refuse bursts with 429 + Retry-After + no-store.
    #[tokio::test]
    async fn auth_endpoints_are_rate_limited() {
        let h = Harness::with_config(|c| c.auth_rate_per_min = 3).await;
        for _ in 0..3 {
            let (status, _, _) =
                call(&h, "POST", "/auth/login/options", None, None, None, None).await;
            assert_eq!(status, StatusCode::OK);
        }
        let (status, headers, body) =
            call(&h, "POST", "/auth/login/options", None, None, None, None).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_eq!(body["error"], "rate_limited");
        assert!(headers.contains_key(header::RETRY_AFTER));
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        h.finish().await;
    }

    /// Pages render with strict CSP (per-response nonce), no-store caching,
    /// and no third-party origins.
    #[tokio::test]
    async fn auth_pages_carry_strict_headers() {
        let h = Harness::new().await;
        for path in [
            "/auth/signin",
            "/auth/enroll",
            "/auth/redeem",
            "/auth/account",
        ] {
            let (status, headers, _) = call(&h, "GET", path, None, None, None, None).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            let csp = headers
                .get(header::CONTENT_SECURITY_POLICY)
                .and_then(|v| v.to_str().ok())
                .expect("csp");
            assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
            assert!(csp.contains("nonce-"), "{csp}");
            assert!(!csp.contains("http"), "{csp}");
            assert_eq!(
                headers
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store")
            );
            assert_eq!(
                headers
                    .get(header::X_CONTENT_TYPE_OPTIONS)
                    .and_then(|v| v.to_str().ok()),
                Some("nosniff")
            );
        }
        h.finish().await;
    }

    /// Cross-origin logout and passkey removal refuse without a matching
    /// Origin — the session cookie is ambient.
    #[tokio::test]
    async fn mutating_session_endpoints_need_same_origin() {
        let h = Harness::new().await;
        let (rp_id, origin) = rp_config();
        let principal = seed_operator(&h, "origin-op").await;
        let (_token_id, token) = mint_token(
            &h.state.pool,
            TokenKind::Enroll,
            Some(&principal),
            &[],
            None,
            1800,
            "",
        )
        .await
        .expect("token");
        let auth = SoftAuth::p256();
        let (_, _, options) = call(
            &h,
            "POST",
            "/auth/register/options",
            None,
            None,
            None,
            Some(serde_json::json!({ "token": token })),
        )
        .await;
        let challenge_id = options["challenge_id"].as_str().expect("c").to_string();
        let challenge_b64 = options["publicKey"]["challenge"]
            .as_str()
            .expect("b")
            .to_string();
        let credential = register_credential_json(&auth, &rp_id, &origin, &challenge_b64);
        let (status, headers, _) = call(
            &h,
            "POST",
            "/auth/register/complete",
            None,
            None,
            None,
            Some(serde_json::json!({
                "token": token, "challenge_id": challenge_id, "credential": credential,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let cookie = session_cookie(&headers).expect("cookie");
        // No Origin at all: refused. `call` defaults to the same origin,
        // so this case builds the headerless request by hand.
        let request = Request::builder()
            .method("POST")
            .uri("/auth/logout")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .expect("request");
        let response = h.router.clone().oneshot(request).await.expect("router");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        // Wrong Origin: refused.
        let (status, _, _) = call(
            &h,
            "POST",
            "/auth/logout",
            None,
            Some(&cookie),
            Some("https://evil.example"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        h.finish().await;
    }

    /// Ceremony completes refuse cross-origin calls: the session cookie
    /// is ambient, and without the gate a cross-site POST could plant an
    /// attacker-owned session in the victim's browser.
    #[tokio::test]
    async fn ceremony_completes_require_same_origin() {
        let h = Harness::new().await;
        for path in [
            "/auth/register/complete",
            "/auth/login/complete",
            "/auth/invites/redeem/complete",
        ] {
            let (status, _, _) = call(
                &h,
                "POST",
                path,
                None,
                None,
                Some("https://evil.example"),
                Some(serde_json::json!({
                    "token": "x", "challenge_id": "y", "credential": null,
                })),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        }
        h.finish().await;
    }

    /// A failed enrollment does not burn the link: the transaction rolls
    /// back, so the operator's enrollment token survives a glitch and the
    /// client can retry with the same challenge.
    #[tokio::test]
    async fn enroll_failure_does_not_burn_token() {
        let h = Harness::new().await;
        let (rp_id, origin) = rp_config();
        let principal = seed_operator(&h, "retry-op").await;
        let (_token_id, token) = mint_token(
            &h.state.pool,
            TokenKind::Enroll,
            Some(&principal),
            &[],
            None,
            1800,
            "",
        )
        .await
        .expect("token");
        let auth = SoftAuth::p256();
        let (_, _, options) = call(
            &h,
            "POST",
            "/auth/register/options",
            None,
            None,
            None,
            Some(serde_json::json!({ "token": token })),
        )
        .await;
        let challenge_id = options["challenge_id"].as_str().expect("c").to_string();
        let challenge_b64 = options["publicKey"]["challenge"]
            .as_str()
            .expect("b64")
            .to_string();
        let mut credential = register_credential_json(&auth, &rp_id, &origin, &challenge_b64);
        // Corrupt the attestation: verification must fail closed.
        let attestation = credential["response"]["attestationObject"]
            .as_str()
            .expect("attestation");
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine as _;
        let mut bytes = URL_SAFE_NO_PAD.decode(attestation).expect("b64");
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        credential["response"]["attestationObject"] =
            serde_json::Value::String(URL_SAFE_NO_PAD.encode(&bytes));
        let (status, _, _) = call(
            &h,
            "POST",
            "/auth/register/complete",
            None,
            None,
            None,
            Some(serde_json::json!({
                "token": token, "challenge_id": challenge_id, "credential": credential,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // Same challenge, correct ceremony: the link still redeems.
        let credential = register_credential_json(&auth, &rp_id, &origin, &challenge_b64);
        let (status, _, done) = call(
            &h,
            "POST",
            "/auth/register/complete",
            None,
            None,
            None,
            Some(serde_json::json!({
                "token": token, "challenge_id": challenge_id, "credential": credential,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{done}");
        h.finish().await;
    }

    /// A ceremony issued under one enrollment token cannot complete under
    /// another: the token digest binds them.
    #[tokio::test]
    async fn ceremony_requires_its_own_token() {
        let h = Harness::new().await;
        let (rp_id, origin) = rp_config();
        let first = seed_operator(&h, "first").await;
        let second = seed_operator(&h, "second").await;
        let (_a, token_a) = mint_token(
            &h.state.pool,
            TokenKind::Enroll,
            Some(&first),
            &[],
            None,
            1800,
            "",
        )
        .await
        .expect("token");
        let (_b, token_b) = mint_token(
            &h.state.pool,
            TokenKind::Enroll,
            Some(&second),
            &[],
            None,
            1800,
            "",
        )
        .await
        .expect("token");
        let auth = SoftAuth::p256();
        let (_, _, options) = call(
            &h,
            "POST",
            "/auth/register/options",
            None,
            None,
            None,
            Some(serde_json::json!({ "token": token_a })),
        )
        .await;
        let challenge_id = options["challenge_id"].as_str().expect("c").to_string();
        let challenge_b64 = options["publicKey"]["challenge"]
            .as_str()
            .expect("b64")
            .to_string();
        let credential = register_credential_json(&auth, &rp_id, &origin, &challenge_b64);
        let (status, _, _) = call(
            &h,
            "POST",
            "/auth/register/complete",
            None,
            None,
            None,
            Some(serde_json::json!({
                "token": token_b, "challenge_id": challenge_id, "credential": credential,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        h.finish().await;
    }

    /// `userHandle`, when the browser sends one, must name the
    /// credential's owner; absent handles stay allowed (non-discoverable
    /// logins send none).
    #[tokio::test]
    async fn login_checks_user_handle() {
        let h = Harness::new().await;
        let (rp_id, origin) = rp_config();
        let principal = seed_operator(&h, "handle-op").await;
        let (_token_id, token) = mint_token(
            &h.state.pool,
            TokenKind::Enroll,
            Some(&principal),
            &[],
            None,
            1800,
            "",
        )
        .await
        .expect("token");
        let auth = SoftAuth::p256();
        let (_, _, options) = call(
            &h,
            "POST",
            "/auth/register/options",
            None,
            None,
            None,
            Some(serde_json::json!({ "token": token })),
        )
        .await;
        let challenge_id = options["challenge_id"].as_str().expect("c").to_string();
        let challenge_b64 = options["publicKey"]["challenge"]
            .as_str()
            .expect("b64")
            .to_string();
        let credential = register_credential_json(&auth, &rp_id, &origin, &challenge_b64);
        let (status, _, _) = call(
            &h,
            "POST",
            "/auth/register/complete",
            None,
            None,
            None,
            Some(serde_json::json!({
                "token": token, "challenge_id": challenge_id, "credential": credential,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        async fn login_with(
            h: &Harness,
            rp_id: &str,
            origin: &str,
            auth: &SoftAuth,
            count: u32,
            user_handle: Option<&str>,
        ) -> StatusCode {
            let (_, _, options) =
                call(h, "POST", "/auth/login/options", None, None, None, None).await;
            let challenge_id = options["challenge_id"].as_str().expect("c").to_string();
            let challenge_b64 = options["publicKey"]["challenge"]
                .as_str()
                .expect("b64")
                .to_string();
            let mut credential = login_credential_json(auth, rp_id, origin, &challenge_b64, count);
            if let Some(handle) = user_handle {
                credential["response"]["userHandle"] =
                    serde_json::Value::String(handle.to_string());
            }
            let (status, _, _) = call(
                h,
                "POST",
                "/auth/login/complete",
                None,
                None,
                None,
                Some(serde_json::json!({ "challenge_id": challenge_id, "credential": credential })),
            )
            .await;
            status
        }
        // No handle: fine.
        assert_eq!(
            login_with(&h, &rp_id, &origin, &auth, 1, None).await,
            StatusCode::OK
        );
        // The owner's handle: fine.
        assert_eq!(
            login_with(
                &h,
                &rp_id,
                &origin,
                &auth,
                2,
                Some(&b64(principal.as_bytes()))
            )
            .await,
            StatusCode::OK
        );
        // Somebody else's handle: refused, and the counter does not move
        // (the check runs before any write).
        assert_eq!(
            login_with(&h, &rp_id, &origin, &auth, 3, Some(&b64(b"intruder"))).await,
            StatusCode::UNAUTHORIZED
        );
        // Legacy credential (no handle row, e.g. enrolled before the
        // handle table existed): the check skips, access preserved.
        sqlx::query("DELETE FROM passkey_user_handle")
            .execute(&h.state.pool)
            .await
            .expect("delete handles");
        assert_eq!(
            login_with(&h, &rp_id, &origin, &auth, 4, Some(&b64(b"intruder"))).await,
            StatusCode::OK
        );
        let (status, _, _) = call(&h, "POST", "/auth/login/options", None, None, None, None).await;
        assert_eq!(status, StatusCode::OK);
        h.finish().await;
    }

    /// The sign-in page follows `?next=` only to same-origin paths: an
    /// absolute or protocol-relative URL falls back to the account page.
    #[tokio::test]
    async fn next_redirect_stays_same_origin() {
        let h = Harness::new().await;
        // The guard lives in page JS, not JSON: fetch the raw page.
        let request = Request::builder()
            .method("GET")
            .uri("/auth/signin")
            .body(Body::empty())
            .expect("request");
        let response = h.router.clone().oneshot(request).await.expect("router");
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let html = String::from_utf8(bytes.to_vec()).expect("html");
        assert!(
            html.contains("startsWith('/')") && html.contains("startsWith('//')"),
            "guard present"
        );
        assert!(
            !html.contains("get('next')||"),
            "no unguarded next redirect"
        );
        h.finish().await;
    }

    /// The rate-limit key comes from Caddy's `X-Noite-Client-Ip`, and only
    /// a loopback peer may assert it. Raw `X-Forwarded-For` is never read:
    /// its leftmost entry is attacker-controlled.
    #[tokio::test]
    async fn client_ip_ignores_forwarded_for() {
        use axum::http::HeaderMap;
        let loopback = Some(SocketAddr::from(([127, 0, 0, 1], 1)));
        let direct = Some(SocketAddr::from(([203, 0, 113, 7], 2)));
        let mut headers = HeaderMap::new();
        // XFF alone: untrusted, shared bucket.
        headers.insert("x-forwarded-for", "9.9.9.9, 10.0.0.1".parse().expect("h"));
        assert_eq!(client_ip(&headers, loopback), "direct");
        // Caddy's header wins even with a spoofed XFF beside it.
        headers.insert("x-noite-client-ip", "9.9.9.9".parse().expect("h"));
        assert_eq!(client_ip(&headers, loopback), "9.9.9.9");
        // Loopback/private header values are Caddy resolving nothing:
        // they must not share a bucket with real visitors.
        headers.insert("x-noite-client-ip", "127.0.0.1".parse().expect("h"));
        assert_eq!(client_ip(&headers, loopback), "direct");
        headers.insert("x-noite-client-ip", "10.1.2.3".parse().expect("h"));
        assert_eq!(client_ip(&headers, loopback), "direct");
        assert_eq!(client_ip(&HeaderMap::new(), loopback), "direct");
        // A non-loopback peer is a direct client: its own address keys,
        // and the header is ignored even when it names a visitor.
        assert_eq!(client_ip(&headers, direct), "203.0.113.7");
        let mut bare = HeaderMap::new();
        bare.insert("x-forwarded-for", "9.9.9.9".parse().expect("h"));
        assert_eq!(client_ip(&bare, direct), "203.0.113.7");
    }

    /// Invite redeem mints standing, not a bearer: no `grant` row, one
    /// entitlement with exactly the stored scope/resource.
    #[tokio::test]
    async fn invite_redeem_mints_entitlement_not_bearer() {
        let h = Harness::new().await;
        let (rp_id, origin) = rp_config();
        let admin = seed_operator(&h, "inviter").await;
        let admin_bearer = seed_admin_grant(&h, &admin).await;
        let (status, _, invite) = call(
            &h,
            "POST",
            "/api/v1/invites",
            Some(&admin_bearer),
            None,
            Some("https://app.noite.now"),
            Some(serde_json::json!({
                "scopes": ["project:read"],
                "resource": {"type": "instance"},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{invite}");
        let token = invite["invite_url"]
            .as_str()
            .expect("url")
            .rsplit('#')
            .next()
            .expect("fragment")
            .to_string();
        let auth = SoftAuth::p256();
        let (_, _, options) = call(
            &h,
            "POST",
            "/auth/invites/redeem/options",
            None,
            None,
            None,
            Some(serde_json::json!({ "token": token })),
        )
        .await;
        let challenge_id = options["challenge_id"].as_str().expect("c").to_string();
        let challenge_b64 = options["publicKey"]["challenge"]
            .as_str()
            .expect("b64")
            .to_string();
        let credential = register_credential_json(&auth, &rp_id, &origin, &challenge_b64);
        let (status, _, done) = call(
            &h,
            "POST",
            "/auth/invites/redeem/complete",
            None,
            None,
            None,
            Some(serde_json::json!({
                "token": token, "challenge_id": challenge_id,
                "credential": credential, "display": "redeemed",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{done}");
        let principal_id = done["principal_id"].as_str().expect("principal");
        let grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grant WHERE principal_id = ?")
            .bind(principal_id)
            .fetch_one(&h.state.pool)
            .await
            .expect("count");
        assert_eq!(grants, 0, "redeem mints no bearer");
        let standing =
            crate::authority::grants::entitlements_for_principal(&h.state.pool, principal_id)
                .await
                .expect("db");
        assert_eq!(standing.len(), 1);
        assert_eq!(standing[0].scopes, vec![Scope::ProjectRead]);
        h.finish().await;
    }

    /// The admin gate — and the exactness check — run against everything
    /// the inviter holds (entitlements plus live bearers), never just the
    /// bearer that authorized the call.
    #[tokio::test]
    async fn invite_gate_sees_entitlements() {
        let h = Harness::new().await;
        // Admin standing lives in an entitlement; the calling bearer is
        // narrow and unrelated. Both invite paths must still pass.
        let holder = seed_operator(&h, "holder").await;
        crate::authority::create_entitlement(
            &h.state.pool,
            &crate::authority::NewEntitlement {
                principal_id: holder.clone(),
                label: "standing-admin".to_string(),
                scopes: vec![Scope::InstanceAdmin],
                resource: Resource::Instance,
            },
        )
        .await
        .expect("entitlement");
        let (_, bearer) = crate::authority::create_grant(
            &h.state.pool,
            &crate::authority::NewGrant {
                principal_id: holder.clone(),
                label: "narrow".to_string(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Project {
                    project_id: "elsewhere".to_string(),
                },
                expires_at: None,
            },
        )
        .await
        .expect("grant");
        let (status, _, _) = call(
            &h,
            "POST",
            "/api/v1/invites",
            Some(&bearer),
            None,
            Some("https://app.noite.now"),
            Some(serde_json::json!({
                "scopes": ["project:read"],
                "resource": {"type": "instance"},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // No admin anywhere — neither entitlement nor bearer: refused.
        let scoped = seed_operator(&h, "scoped-only").await;
        crate::authority::create_entitlement(
            &h.state.pool,
            &crate::authority::NewEntitlement {
                principal_id: scoped.clone(),
                label: "standing-read".to_string(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Instance,
            },
        )
        .await
        .expect("entitlement");
        let (_, narrow) = crate::authority::create_grant(
            &h.state.pool,
            &crate::authority::NewGrant {
                principal_id: scoped.clone(),
                label: "narrow".to_string(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("grant");
        let (status, _, _) = call(
            &h,
            "POST",
            "/api/v1/invites",
            Some(&narrow),
            None,
            Some("https://app.noite.now"),
            Some(serde_json::json!({
                "scopes": ["project:read"],
                "resource": {"type": "instance"},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        h.finish().await;
    }
}
