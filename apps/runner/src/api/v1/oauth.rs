//! OAuth 2.1 authorization server (stack spec §4.4).
//!
//! First-party dashboard clients (the fixed `app.noite.now` pair and localhost
//! dev) are pre-known: no registration row, no client secret, loopback or
//! exact-https redirects only. Third-party clients register per RFC 7591
//! (`POST /oauth/register`) and authenticate as public clients
//! (`token_endpoint_auth_method: none`); the authorization code is bound to
//! the client's exact `redirect_uri` and S256 PKCE verifier, and refresh
//! tokens rotate with reuse-kill, so a leaked code or refresh token is
//! useless without the other half. Client metadata documents (CIMD, RFC
//! 8707-style `client_id` URLs) are fetched with an SSRF guard: https only,
//! single DNS names, every resolved IP globally routable, redirect-chasing
//! off, 64 KiB cap, 5 s timeout.
//!
//! Every grant the token endpoint mints is a live bearer row (15 min access)
//! or a refresh family row; `held_access` stays the single entitlement
//! reader, so disabling a principal kills its OAuth grants on the next
//! request with no extra plumbing. Pages ride on the session cookie through
//! the shared `/auth/*` middleware; the authorize/consent/token trio has its
//! own per-IP backstop limiters on top.

use std::net::SocketAddr;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Form, OriginalUri, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::api::v1::auth::{
    client_ip, db_unavailable, deny, limited, limits_for, no_store, page, page_with_form_action,
    parse_scope_list, resource_from_wire, same_origin, session_token_from, AuthError, AuthLimits,
    PeerIp, SessionAccess, AUTH_BODY_MAX,
};
use crate::authority::oauth::{self, NewClient, NewRefresh, ResolvedClient};
use crate::authority::{
    bearer_digest, begin_immediate, create_grant_with_origin, held_access, held_refresh_access,
    oidc, revoke_grant_by_digest, write_audit, write_audit_with_extra_scopes, Access, AuditEntry,
    NewGrant, Resource, Scope,
};
use crate::config::Config;

use crate::service::limits::KeyRateLimiter;
use crate::AppState;

/// The native dashboard's fixed client id, and its exact redirect allow-list.
/// Re-exported store vocabulary: the pre-known dashboard id, the localhost
/// dev id, the `offline_access` scope word (never a [`Scope`]: it dies at
/// the token endpoint instead of ever reaching a grant row), and the
/// 15-minute access-bearer lifetime (stack spec §4.4).
static DCR_LIMITER: LazyLock<AuthLimits> =
    LazyLock::new(|| Arc::new(KeyRateLimiter::with_budget(10, Duration::from_secs(3600))));
static TOKEN_LIMITER: LazyLock<AuthLimits> =
    LazyLock::new(|| Arc::new(KeyRateLimiter::with_budget(60, Duration::from_secs(60))));

/// Public OAuth endpoints: metadata, registration, token, revocation.
pub fn public_oauth_router(_state: AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server_meta),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource_meta),
        )
        .route("/oauth/register", post(register_client))
        .route("/oauth/token", post(token_endpoint))
        .route("/oauth/revoke", post(revoke_endpoint))
}

/// Session-gated OAuth endpoints: authorize + consent. The session check
/// lives inside the handlers (not a shared layer): `prompt=none` without a
/// session must return a `login_required` redirect to the client's
/// `redirect_uri` (stack spec §4.4), and an interactive request without one
/// bounces to the login page — a bare 401 would strand a top-level
/// navigation with no recovery path.
pub fn oauth_session_router(state: AppState) -> Router<AppState> {
    let limits = limits_for(&state);
    Router::new()
        .route("/oauth/authorize", get(authorize_page))
        .route("/oauth/consent", post(consent_decision))
        .route_layer(from_fn_with_state(limits, backstop))
        .with_state(state)
}

/// Bearer-gated GitHub OIDC trust management (`instance:admin`). Mounted
/// inside the grant middleware like the other `/api/v1/*` routes.
pub(crate) fn authenticated_router() -> Router<AppState> {
    use crate::api::v1::V1RouteExt;
    Router::new()
        .v1_route(
            "/oidc-trust",
            post(create_trust_policy).get(list_trust_policies),
        )
        .v1_route("/oidc-trust/{id}", delete(delete_trust_policy))
        .v1_route(
            "/workload-trust",
            post(create_workload_policy).get(list_workload_policies),
        )
        .v1_route("/workload-trust/{id}", delete(delete_workload_policy))
}

/// The session behind the cookie, if it is live. Unknown, revoked, expired,
/// and disabled-principal sessions all read as `None`: a session failure
/// is never distinguished from a missing one (same contract as the
/// `/auth/*` gate).
async fn oauth_session(pool: &SqlitePool, headers: &HeaderMap) -> Option<SessionAccess> {
    let token = session_token_from(headers)?;
    let info = crate::authority::load_session(pool, &token).await.ok()??;
    Some(SessionAccess {
        session_id: info.session_id,
        principal_id: info.principal_id,
        principal_kind: info.principal_kind,
        principal_display: info.principal_display,
        auth_time: info.auth_time,
    })
}

/// Shared per-IP backstop for the authorize/consent pages: runs outside the
/// session gate so logged-out browsers share the same budget as the login
/// page they bounce to.
async fn backstop(
    State(limits): State<AuthLimits>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    let key = client_ip(req.headers(), peer);
    if let Some(denied) = limited(&limits, &key).await {
        return denied;
    }
    next.run(req).await
}

#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        authorization_server_meta,
        protected_resource_meta,
        register_client,
        token_endpoint,
        revoke_endpoint,
        create_trust_policy,
        list_trust_policies,
        delete_trust_policy,
        create_workload_policy,
        list_workload_policies,
        delete_workload_policy
    ),
    components(schemas(
        AuthError,
        RegisterRequest,
        RegisterResponse,
        TokenOk,
        RevokeForm,
        TrustPolicyRequest,
        TrustPolicyResponse,
        WorkloadPolicyRequest,
        WorkloadPolicyResponse
    ))
)]
pub struct OAuthApi;

/// Local error shape: the shared [`deny`] envelope with a fixed machine
/// word (the OAuth errors themselves travel the redirect or the
/// `token_err` JSON, never this envelope).
fn bad(status: StatusCode, message: &'static str) -> Response {
    deny(status, "oauth_error", message, None)
}

#[utoipa::path(get, path = "/.well-known/oauth-authorization-server", responses((status = 200, description = "RFC 8414 authorization server metadata")))]
async fn authorization_server_meta(State(state): State<AppState>) -> impl IntoResponse {
    let issuer = state.config.public_api_origin();
    Json(serde_json::json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/oauth/authorize"),
        "token_endpoint": format!("{issuer}/oauth/token"),
        "revocation_endpoint": format!("{issuer}/oauth/revoke"),
        "registration_endpoint": format!("{issuer}/oauth/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token", "urn:ietf:params:oauth:grant-type:token-exchange"],
        "code_challenge_methods_supported": ["S256"],
        "scopes_supported": all_scope_names(),
        "token_endpoint_auth_methods_supported": ["none"],
        "revocation_endpoint_auth_methods_supported": ["none"],
    }))
}

#[utoipa::path(get, path = "/.well-known/oauth-protected-resource", responses((status = 200, description = "RFC 9728 protected resource metadata")))]
async fn protected_resource_meta(State(state): State<AppState>) -> impl IntoResponse {
    let resource = state.config.public_api_origin();
    Json(serde_json::json!({
        "resource": resource,
        "authorization_servers": [resource],
        "scopes_supported": all_scope_names(),
        "bearer_methods_supported": ["header"],
    }))
}

fn all_scope_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = Scope::ALL.to_vec();
    names.push(oauth::OFFLINE_SCOPE);
    names
}

// ---------------------------------------------------------------------------
// Client resolution
// ---------------------------------------------------------------------------

/// Resolve `client_id` to its redirect set. Pre-known first (no row, no
/// fetch), then a registered `nc_` row, then a CIMD URL (https, SSRF-checked,
/// cached). Unknown or unresolvable → `None`, and the caller renders a
/// plain 400 (there is no safe redirect to bounce to).
async fn resolve_client(
    pool: &SqlitePool,
    config: &Config,
    client_id: &str,
) -> Option<ResolvedClient> {
    if client_id == oauth::FIRST_PARTY_CLIENT_ID {
        return Some(oauth::first_party_client());
    }
    if client_id == oauth::DEV_CLIENT_ID {
        return Some(oauth::dev_client(config.public_api_origin_is_loopback()));
    }
    if client_id.starts_with("nc_") {
        return oauth::registered_client(pool, client_id).await.ok()?;
    }
    let doc_url = oauth::normalize_cimd_url(client_id)?;
    let doc = fetch_cimd(pool, &doc_url).await?;
    Some(ResolvedClient {
        id: doc_url.clone(),
        display: if doc.client_name.is_empty() {
            doc_url
        } else {
            doc.client_name
        },
        redirect_uris: doc.redirect_uris,
        // CIMD clients are public third parties: no refresh families. A
        // CIMD document cannot opt into `offline_access`.
        allow_refresh: false,
    })
}

/// Whether `redirect_uri` is usable for `client`: the store's registered-set
/// match, plus the dev client's loopback rule.
fn redirect_ok(client: &ResolvedClient, redirect_uri: &str) -> bool {
    oauth::redirect_ok_for(client, redirect_uri)
}

// ---------------------------------------------------------------------------
// CIMD fetch (SSRF-guarded)
// ---------------------------------------------------------------------------

/// Fetch a CIMD document: cache first (positive and negative), then a
/// single guarded HTTPS GET with no redirect-following. Redirects are chased
/// by hand (max 3) so every hop re-passes the SSRF guard.
async fn fetch_cimd(pool: &SqlitePool, url: &str) -> Option<oauth::ClientDoc> {
    if let Ok(Some(cached)) = oauth::cimd_cached(pool, url).await {
        return cached;
    }
    let doc = fetch_cimd_guarded(url, 0).await;
    let _ = oauth::cimd_store(pool, url, doc.as_ref()).await;
    doc.as_ref().and_then(|v| oauth::parse_client_doc(v).ok())
}

fn fetch_cimd_guarded(
    url: &str,
    depth: usize,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<serde_json::Value>> + Send>> {
    let url = url.to_string();
    Box::pin(async move {
        if depth > 3 {
            return None;
        }
        // Normalize first (canonical cache key, canonical consent id),
        // then resolve once and pin the TLS connection to the checked
        // addresses: a second DNS lookup at connect time would re-open
        // the rebinding window the check just closed.
        let url = oauth::normalize_cimd_url(&url)?;
        let parsed = reqwest::Url::parse(&url).ok()?;
        let host = parsed.host_str()?.to_string();
        let port = parsed.port_or_known_default()?;
        let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
            .await
            .ok()?
            .collect();
        let ips: Vec<std::net::IpAddr> = addrs.iter().map(|a| a.ip()).collect();
        if !oauth::ips_are_public(&ips) {
            return None;
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .resolve_to_addrs(&host, &addrs)
            .build()
            .ok()?;
        let res = client
            .get(&url)
            .header("accept", "application/json")
            .send()
            .await
            .ok()?;
        if (300..400).contains(&res.status().as_u16()) {
            let next = res.headers().get("location")?.to_str().ok()?.to_string();
            return fetch_cimd_guarded(&next, depth + 1).await;
        }
        if !res.status().is_success() {
            return None;
        }
        let bytes = res.bytes().await.ok()?;
        if bytes.len() > oauth::CIMD_MAX_BYTES {
            return None;
        }
        let text = String::from_utf8(bytes.to_vec()).ok()?;
        serde_json::from_str::<serde_json::Value>(&text).ok()
    })
}

// ---------------------------------------------------------------------------
// Dynamic client registration (RFC 7591, public clients)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct RegisterRequest {
    pub redirect_uris: Vec<String>,
    pub client_name: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RegisterResponse {
    pub client_id: String,
    pub redirect_uris: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    pub grant_types: Vec<String>,
    pub token_endpoint_auth_method: String,
}

#[utoipa::path(post, path = "/oauth/register", request_body = RegisterRequest, responses((status = 201, description = "Registered public client", body = RegisterResponse), (status = 400, description = "Bad registration", body = AuthError), (status = 429, description = "Rate limited", body = AuthError)))]
async fn register_client(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: PeerIp,
    body: bytes::Bytes,
) -> Response {
    if body.len() > AUTH_BODY_MAX {
        return bad(StatusCode::PAYLOAD_TOO_LARGE, "too large");
    }
    let req: RegisterRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => return bad(StatusCode::BAD_REQUEST, "invalid JSON"),
    };
    if req.redirect_uris.is_empty() || req.redirect_uris.len() > 10 {
        return bad(StatusCode::BAD_REQUEST, "1..=10 redirect_uris required");
    }
    let mut uris = Vec::with_capacity(req.redirect_uris.len());
    for uri in &req.redirect_uris {
        if oauth::parse_redirect_uri(uri).is_none() {
            return bad(StatusCode::BAD_REQUEST, "unusable redirect_uri");
        }
        uris.push(uri.clone());
    }
    let name = req.client_name.unwrap_or_default();
    if name.len() > 200 {
        return bad(StatusCode::BAD_REQUEST, "client_name too long");
    }
    // DCR keeps its own hourly budget (not the shared /auth one) so a
    // registration burst never eats the login budget.
    if DCR_LIMITER
        .decision(&client_ip(&headers, peer.0), Instant::now())
        .is_err()
    {
        return bad(StatusCode::TOO_MANY_REQUESTS, "slow down");
    }
    let stored_name = if name.is_empty() {
        "(unnamed client)".to_string()
    } else {
        name.clone()
    };
    let id = match oauth::create_client(
        &state.pool,
        &NewClient {
            redirect_uris: uris.clone(),
            name: stored_name,
        },
    )
    .await
    {
        Ok(id) => id,
        Err(_) => return bad(StatusCode::SERVICE_UNAVAILABLE, "try again"),
    };
    let _ = write_audit(
        &state.pool,
        &AuditEntry {
            actor_id: id.clone(),
            grant_id: String::new(),
            action: "oauth.register".to_string(),
            project_id: None,
            target_id: None,
            sha: None,
            scopes: Vec::new(),
            outcome: "ok".to_string(),
        },
    )
    .await;
    (
        StatusCode::CREATED,
        Json(RegisterResponse {
            client_id: id,
            redirect_uris: uris,
            client_name: if name.is_empty() { None } else { Some(name) },
            grant_types: vec![
                "authorization_code".to_string(),
                "refresh_token".to_string(),
            ],
            token_endpoint_auth_method: "none".to_string(),
        }),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Authorize + consent (session-gated pages)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct AuthorizeQuery {
    client_id: Option<String>,
    redirect_uri: Option<String>,
    response_type: Option<String>,
    scope: Option<String>,
    state: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    resource: Option<String>,
    prompt: Option<String>,
    max_age: Option<String>,
}

/// Split an OAuth space-delimited `scope` string: validated [`Scope`]s plus
/// whether `offline_access` was asked for. Unknown words refuse the whole
/// set (fail closed, never silently narrow).
fn parse_scope_param(raw: &str) -> Option<(Vec<Scope>, bool)> {
    let mut scopes = Vec::new();
    let mut offline = false;
    let mut any = false;
    for word in raw.split_whitespace() {
        any = true;
        if word == oauth::OFFLINE_SCOPE {
            offline = true;
            continue;
        }
        scopes.push(Scope::parse(word)?);
    }
    if !any {
        return None;
    }
    Some((scopes, offline))
}

/// Parse an RFC 8707 `resource` indicator. Absent means the instance; the
/// `noite:` URIs name exactly one project or target. Anything else refuses.
fn parse_resource_param(raw: Option<&str>) -> Option<Resource> {
    let raw = raw?;
    if raw.is_empty() {
        return None;
    }
    let rest = raw.strip_prefix("noite:")?;
    let mut parts = rest.split(':');
    match parts.next()? {
        "instance" => {
            if parts.next().is_none() {
                Some(Resource::Instance)
            } else {
                None
            }
        }
        "project" => {
            let id = parts.next()?;
            if id.is_empty() || parts.next().is_some() {
                return None;
            }
            Some(Resource::Project {
                project_id: id.to_string(),
            })
        }
        "target" => {
            let pid = parts.next()?;
            let tid = parts.next()?;
            if pid.is_empty() || tid.is_empty() || parts.next().is_some() {
                return None;
            }
            Some(Resource::Target {
                project_id: pid.to_string(),
                target_id: tid.to_string(),
            })
        }
        _ => None,
    }
}

/// The requested scopes that the principal actually holds on the exact
/// resource: the union of live entitlements and unexpired bearers decides,
/// never the session or the page's hidden fields.
fn grantable_subset(held: &[Access], scopes: &[Scope], resource: &Resource) -> Vec<Scope> {
    let (rtype, pid, tid) = resource.parts();
    let (project_id, target_id) = match rtype {
        "instance" => (None, None),
        _ => (pid, tid),
    };
    scopes
        .iter()
        .copied()
        .filter(|s| held.iter().any(|a| a.allows(*s, project_id, target_id)))
        .collect()
}

/// Every requested scope must be held on the exact resource.
fn grantable(held: &[Access], scopes: &[Scope], resource: &Resource) -> bool {
    grantable_subset(held, scopes, resource).len() == scopes.len()
}

/// Pre-known first-party clients (the console and localhost dev) may ask
/// broadly and receive the intersection with their held grants, so their
/// scope set follows grant changes instead of failing the whole request.
/// Every other client must fit inside its grants exactly.
fn narrows_to_held(client: &ResolvedClient) -> bool {
    client.id == oauth::FIRST_PARTY_CLIENT_ID || client.id == oauth::DEV_CLIENT_ID
}

/// Percent-encode one query value (codes are URL-safe already; `state` is
/// caller-controlled and must not break the redirect target).
fn enc(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Minimal HTML escape for client-supplied strings on the consent page
/// (DCR `client_name`, `state` echo, scope names).
fn esc(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

fn redirect_with_params(base: &str, query: &str) -> Response {
    let loc = format!("{base}?{query}");
    let res = (StatusCode::FOUND, [(header::LOCATION, loc)]).into_response();
    no_store(res)
}

fn error_redirect(
    base: &str,
    issuer: &str,
    error: &str,
    description: &str,
    state: Option<&str>,
) -> Response {
    let mut query = format!(
        "iss={}&error={error}&error_description={}",
        enc(issuer),
        enc(description)
    );
    if let Some(s) = state {
        query.push_str("&state=");
        query.push_str(&enc(s));
    }
    redirect_with_params(base, &query)
}

fn code_redirect(base: &str, issuer: &str, code: &str, state: Option<&str>) -> Response {
    let mut query = format!("iss={}&code={}", enc(issuer), enc(code));
    if let Some(s) = state {
        query.push_str("&state=");
        query.push_str(&enc(s));
    }
    redirect_with_params(base, &query)
}

fn oauth_400(message: &str) -> Response {
    let mut res = no_store(page(
        "OAuth error",
        "OAuth request refused",
        &format!("<p>{}</p>", esc(message)),
        "",
    ));
    *res.status_mut() = StatusCode::BAD_REQUEST;
    res
}

/// Validated authorize request: everything downstream (consent page, prompt
/// handling, code minting) shares this so the checks cannot drift.
struct ValidAuthorize {
    client: ResolvedClient,
    redirect_uri: String,
    scopes: Vec<Scope>,
    offline: bool,
    resource: Resource,
    state: Option<String>,
    challenge: String,
    max_age: Option<u64>,
    auth_ref: Option<String>,
    auth_ref_scope: Option<String>,
}

/// Validate the query WITHOUT deciding interaction: client, redirect,
/// response type, state size, PKCE shape, scopes, resource, prompt word,
/// grantable-against-held, and the offline gate.
fn validate_authorize(
    q: &AuthorizeQuery,
    client: ResolvedClient,
    held: &[Access],
    issuer: &str,
) -> Result<ValidAuthorize, Box<Response>> {
    let redirect_uri = q.redirect_uri.clone().unwrap_or_default();
    if redirect_uri.is_empty() || !redirect_ok(&client, &redirect_uri) {
        // No safe place to bounce: plain 400, never a redirect.
        return Err(Box::new(oauth_400("unknown redirect_uri for this client")));
    }
    let err = |e: &str, d: &str| {
        Box::new(error_redirect(
            &redirect_uri,
            issuer,
            e,
            d,
            q.state.as_deref(),
        ))
    };
    if q.response_type.as_deref() != Some("code") {
        return Err(err(
            "unsupported_response_type",
            "response_type must be code",
        ));
    }
    if q.state.as_ref().is_some_and(|s| s.len() > 2048) {
        return Err(Box::new(oauth_400("state too long")));
    }
    let challenge = q.code_challenge.clone().unwrap_or_default();
    if !oauth::pkce_shapes_ok(&challenge, q.code_challenge_method.as_deref()) {
        return Err(err(
            "invalid_request",
            "code_challenge with method S256 required",
        ));
    }
    let (scopes, offline) = match q.scope.as_deref().map(parse_scope_param) {
        Some(Some(parsed)) => parsed,
        _ => {
            return Err(err(
                "invalid_scope",
                "scope must name at least one known scope",
            ));
        }
    };
    if scopes.is_empty() {
        return Err(err(
            "invalid_scope",
            "scope must name at least one known scope",
        ));
    }
    let resource = match &q.resource {
        None => Resource::Instance,
        Some(raw) => match parse_resource_param(Some(raw)) {
            Some(r) => r,
            None => {
                return Err(err(
                    "invalid_target",
                    "resource must be noite:instance, noite:project:<id> or noite:target:<pid>:<tid>",
                ));
            }
        },
    };
    match q.prompt.as_deref() {
        None | Some("none") | Some("consent") | Some("login") => {}
        _ => {
            return Err(err(
                "invalid_request",
                "prompt must be none, consent or login",
            ));
        }
    }
    let max_age = match crate::identity::parse_max_age(q.max_age.as_deref()) {
        Ok(value) => value,
        Err(()) => {
            return Err(err(
                "invalid_request",
                "max_age must be a non-negative integer",
            ));
        }
    };
    let allowed = grantable_subset(held, &scopes, &resource);
    if narrows_to_held(&client) {
        if allowed.is_empty() {
            return Err(err(
                "invalid_scope",
                "requested scope exceeds this principal's grants",
            ));
        }
    } else if allowed.len() != scopes.len() {
        return Err(err(
            "invalid_scope",
            "requested scope exceeds this principal's grants",
        ));
    }
    let scopes = allowed;
    if offline && !client.allow_refresh {
        return Err(err(
            "invalid_scope",
            "offline_access is not offered to this client",
        ));
    }
    Ok(ValidAuthorize {
        client,
        redirect_uri,
        scopes,
        offline,
        resource,
        state: q.state.clone(),
        challenge,
        max_age,
        auth_ref: None,
        auth_ref_scope: None,
    })
}

async fn authorize_page(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Query(q): Query<AuthorizeQuery>,
) -> Response {
    // No live session: `prompt=none` returns `login_required` to the
    // client's redirect (stack spec §4.4); an interactive request bounces to
    // the login page with the full authorize URL as `?next=`.
    let issuer = state.config.public_api_origin();
    let path_and_query = uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/oauth/authorize");
    let Some(access) = oauth_session(&state.pool, &headers).await else {
        let client_id = q.client_id.clone().unwrap_or_default();
        let Some(client) = resolve_client(&state.pool, &state.config, &client_id).await else {
            return oauth_400("unknown client");
        };
        let redirect_uri = q.redirect_uri.clone().unwrap_or_default();
        if redirect_uri.is_empty() || !redirect_ok(&client, &redirect_uri) {
            return oauth_400("unknown redirect_uri for this client");
        }
        let max_age = match crate::identity::parse_max_age(q.max_age.as_deref()) {
            Ok(value) => value,
            Err(()) => {
                return error_redirect(
                    &redirect_uri,
                    &issuer,
                    "invalid_request",
                    "max_age must be a non-negative integer",
                    q.state.as_deref(),
                );
            }
        };
        if q.prompt.as_deref() == Some("none") {
            return error_redirect(
                &redirect_uri,
                &issuer,
                "login_required",
                "no live session",
                q.state.as_deref(),
            );
        }
        let mut next = path_and_query.to_string();
        if let Some(max_age) = max_age {
            let master = match state.config.require_master_key() {
                Ok(master) => master,
                Err(_) => return db_unavailable(),
            };
            match crate::identity::add_fresh_ref(
                master,
                &issuer,
                crate::identity::OAUTH_AUTHORIZE_FLOW,
                &next,
                max_age,
            ) {
                Ok(with_ref) => next = with_ref,
                Err(_) => return db_unavailable(),
            }
        }
        return crate::api::v1::auth::start_operator_handoff(
            &state,
            &next,
            "oauth_authorize",
            max_age,
        )
        .await;
    };
    let client_id = q.client_id.clone().unwrap_or_default();
    if client_id.is_empty() {
        return oauth_400("unknown client");
    }
    let Some(client) = resolve_client(&state.pool, &state.config, &client_id).await else {
        return oauth_400("unknown client");
    };
    let held = match held_access(&state.pool, &access.principal_id).await {
        Ok(held) => held,
        Err(_) => return bad(StatusCode::SERVICE_UNAVAILABLE, "try again"),
    };
    let mut valid = match validate_authorize(&q, client, &held, &issuer) {
        Ok(valid) => valid,
        Err(res) => return *res,
    };
    // With max_age present the rotation must be backed by the operator
    // hand-off. A signed freshness reference appended to the authorize URL
    // proves this continuation came back from the hand-off, and the runner
    // session's carried passkey assertion must satisfy the same max_age rule
    // as the Noite ID side; anything else re-handoffs.
    let mut fresh_handoff = false;
    if let Some(max_age) = valid.max_age {
        let master = match state.config.require_master_key() {
            Ok(master) => master,
            Err(_) => return db_unavailable(),
        };
        let ref_start = crate::identity::verify_fresh_ref(
            master,
            &issuer,
            crate::identity::OAUTH_AUTHORIZE_FLOW,
            path_and_query,
            max_age,
        );
        fresh_handoff = ref_start.is_some()
            && crate::identity::auth_time_satisfies_max_age(
                access.auth_time,
                max_age,
                chrono::Utc::now(),
                ref_start,
            );
        if !fresh_handoff {
            if q.prompt.as_deref() == Some("none") {
                return error_redirect(
                    &valid.redirect_uri,
                    &issuer,
                    "login_required",
                    "max_age requires re-authentication",
                    valid.state.as_deref(),
                );
            }
            let next = match crate::identity::add_fresh_ref(
                master,
                &issuer,
                crate::identity::OAUTH_AUTHORIZE_FLOW,
                path_and_query,
                max_age,
            ) {
                Ok(next) => next,
                Err(_) => return db_unavailable(),
            };
            return crate::api::v1::auth::start_operator_handoff(
                &state,
                &next,
                "oauth_authorize",
                Some(max_age),
            )
            .await;
        }
        valid.auth_ref = crate::identity::fresh_ref_token(path_and_query).map(str::to_string);
        valid.auth_ref_scope = valid.auth_ref.as_ref().map(|_| path_and_query.to_string());
    }
    let prompt = match q.prompt.as_deref() {
        Some("login") if fresh_handoff => None,
        other => other,
    };
    // Silent paths: prompt=none with stored consent covering the request,
    // or a first-party client the principal already consented to (the
    // dashboard never re-asks). Consent rows only ever widen the stored set
    // up to what was approved, so coverage implies approval.
    let covered =
        match oauth::find_consent(&state.pool, &access.principal_id, &valid.client.id).await {
            Ok(Some(view)) => {
                let names: Vec<String> = valid
                    .scopes
                    .iter()
                    .map(|sc| sc.as_str().to_string())
                    .collect();
                oauth::consent_covers(&view, &names, &valid.resource, valid.offline)
            }
            _ => false,
        };
    let silent = prompt == Some("none")
        || (prompt.is_none()
            && (valid.client.id == oauth::FIRST_PARTY_CLIENT_ID
                || valid.client.id == oauth::DEV_CLIENT_ID)
            && covered);
    if silent {
        if !covered {
            // prompt=none without coverage: the standard error, not a page.
            return error_redirect(
                &valid.redirect_uri,
                &issuer,
                "consent_required",
                "no stored consent covers this request",
                valid.state.as_deref(),
            );
        }
        return mint_code_redirect(
            &state.pool,
            &access.principal_id,
            access.auth_time,
            &valid,
            &issuer,
        )
        .await;
    }
    if prompt == Some("login") {
        // Force re-authentication: bounce through the login page with the
        // full authorize URL as `next` (same-origin enforced there).
        return crate::api::v1::auth::start_operator_handoff(
            &state,
            path_and_query,
            "oauth_consent",
            None,
        )
        .await;
    }
    render_consent(&valid)
}

/// Mint the code and bounce to the client. Records the consent row (the
/// approved set is exactly what was validated) and audits the mint in the
/// same transaction as the code insert.
async fn mint_code_redirect(
    pool: &SqlitePool,
    principal_id: &str,
    auth_time_ms: i64,
    valid: &ValidAuthorize,
    issuer: &str,
) -> Response {
    let mut tx = match begin_immediate(pool).await {
        Ok(tx) => tx,
        Err(_) => {
            return error_redirect(
                &valid.redirect_uri,
                issuer,
                "server_error",
                "try again",
                valid.state.as_deref(),
            );
        }
    };
    let stored_scopes: Vec<String> = valid
        .scopes
        .iter()
        .map(|s| s.as_str().to_string())
        .chain(valid.offline.then(|| oauth::OFFLINE_SCOPE.to_string()))
        .collect();
    let code = oauth::NewCode {
        client_id: valid.client.id.clone(),
        principal_id: principal_id.to_string(),
        redirect_uri: valid.redirect_uri.clone(),
        challenge: valid.challenge.clone(),
        scopes: stored_scopes.clone(),
        resource: valid.resource.clone(),
        auth_time: auth_time_ms.div_euclid(1000),
    };
    let value = match oauth::issue_code(&mut *tx, &code).await {
        Ok(value) => value,
        Err(_) => {
            return error_redirect(
                &valid.redirect_uri,
                issuer,
                "server_error",
                "try again",
                valid.state.as_deref(),
            );
        }
    };
    let _ = write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: principal_id.to_string(),
            grant_id: String::new(),
            action: "oauth.code".to_string(),
            project_id: valid.resource.parts().1.map(str::to_owned),
            target_id: valid.resource.parts().2.map(str::to_owned),
            sha: None,
            scopes: valid.scopes.clone(),
            outcome: "ok".to_string(),
        },
    )
    .await;
    if oauth::record_consent(
        &mut *tx,
        principal_id,
        &valid.client.id,
        &stored_scopes,
        &valid.resource,
    )
    .await
    .is_err()
    {
        return error_redirect(
            &valid.redirect_uri,
            issuer,
            "server_error",
            "try again",
            valid.state.as_deref(),
        );
    }
    if tx.commit().await.is_err() {
        return error_redirect(
            &valid.redirect_uri,
            issuer,
            "server_error",
            "try again",
            valid.state.as_deref(),
        );
    }
    code_redirect(&valid.redirect_uri, issuer, &value, valid.state.as_deref())
}

fn render_consent(valid: &ValidAuthorize) -> Response {
    let mut scopes_html = String::new();
    for scope in &valid.scopes {
        let name = scope.as_str();
        scopes_html.push_str(&format!(
            "<label><input type=\"checkbox\" name=\"scope\" value=\"{name}\" checked> <code>{name}</code></label><br>"
        ));
    }
    if valid.offline {
        let flag = oauth::OFFLINE_SCOPE;
        let checked = if valid.client.id == oauth::FIRST_PARTY_CLIENT_ID {
            " checked"
        } else {
            ""
        };
        scopes_html.push_str(&format!(
            "<label><input type=\"checkbox\" name=\"scope\" value=\"{flag}\"{checked}> <code>{flag}</code> (stay signed in: refresh tokens)</label><br>"
        ));
    }
    let resource_label = match &valid.resource {
        Resource::Instance => "this instance".to_string(),
        Resource::Project { project_id } => format!("project {}", esc(project_id)),
        Resource::Target {
            project_id,
            target_id,
        } => {
            format!("target {} of project {}", esc(target_id), esc(project_id))
        }
    };
    let hidden = |name: &str, value: &str| {
        format!(
            "<input type=\"hidden\" name=\"{name}\" value=\"{esc_value}\">",
            esc_value = esc(value)
        )
    };
    // No hidden `scope` copy: the checkboxes are the only scope source.
    // A hidden copy would re-add anything the user unchecked (including
    // `offline_access`, whose box defaults off), silently granting what
    // was refused.
    let body = format!(
        "<p><strong>{client}</strong> asks for access to {resource} with these scopes. Uncheck anything you refuse; the token endpoint can never exceed what you leave checked.</p>\
        <form method=\"post\" action=\"/oauth/consent\">\
        {h_client}{h_redirect}{h_state}{h_challenge}{h_method}{h_resource}\
        {h_max_age}{h_auth_ref}{h_auth_ref_scope}\
        {scopes_html}\
        <button type=\"submit\" name=\"decision\" value=\"allow\">Allow</button> \
        <button type=\"submit\" name=\"decision\" value=\"deny\">Deny</button>\
        </form>",
        client = esc(&valid.client.display),
        resource = resource_label,
        h_client = hidden("client_id", &valid.client.id),
        h_redirect = hidden("redirect_uri", &valid.redirect_uri),
        h_state = valid.state.as_ref().map(|s| hidden("state", s)).unwrap_or_default(),
        h_challenge = hidden("code_challenge", &valid.challenge),
        h_method = hidden("code_challenge_method", "S256"),
        h_resource = hidden("resource", &resource_roundtrip(&valid.resource)),
        h_max_age = valid.max_age.map(|m| hidden("max_age", &m.to_string())).unwrap_or_default(),
        h_auth_ref = valid.auth_ref.as_deref().map(|t| hidden("auth_ref", t)).unwrap_or_default(),
        h_auth_ref_scope = valid.auth_ref_scope.as_deref().map(|s| hidden("auth_ref_scope", s)).unwrap_or_default(),
        scopes_html = scopes_html,
    );
    // The consent POST 302-bounces to the client's redirect, and Chromium
    // enforces `form-action` on that hop: the page must allow the validated
    // redirect origin or the navigation aborts. Fail closed when the
    // redirect has no derivable origin (it already passed registration
    // matching, so this is unreachable in practice).
    let Some(action_origin) = oauth::redirect_origin(&valid.redirect_uri) else {
        return oauth_400("unknown redirect_uri for this client");
    };
    no_store(page_with_form_action(
        "Authorize access",
        "Authorize access",
        &body,
        "",
        &action_origin,
    ))
}

fn resource_roundtrip(resource: &Resource) -> String {
    match resource {
        Resource::Instance => "noite:instance".to_string(),
        Resource::Project { project_id } => format!("noite:project:{project_id}"),
        Resource::Target {
            project_id,
            target_id,
        } => {
            format!("noite:target:{project_id}:{target_id}")
        }
    }
}

/// The consent decision: re-validates everything against live grants (the
/// page's hidden fields are untrusted input), records narrowed consent, and
/// mints the code — or bounces `access_denied`.
async fn consent_decision(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<Vec<(String, String)>>,
) -> Response {
    if !same_origin(&state, &headers) {
        return bad(StatusCode::FORBIDDEN, "same-origin only");
    }
    // POSTs never redirect to a login page: without a live session the
    // decision is refused outright.
    let issuer = state.config.public_api_origin();
    let Some(access) = oauth_session(&state.pool, &headers).await else {
        return bad(StatusCode::UNAUTHORIZED, "login required");
    };
    let one = |key: &str| {
        form.iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    // Client + redirect first: denial needs a safe place to bounce.
    let client_id = one("client_id");
    let Some(client) = resolve_client(&state.pool, &state.config, &client_id).await else {
        return oauth_400("unknown client");
    };
    let redirect_uri = one("redirect_uri");
    if redirect_uri.is_empty() || !redirect_ok(&client, &redirect_uri) {
        return oauth_400("unknown redirect_uri for this client");
    }
    let state_echo = form
        .iter()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.clone());
    if one("decision") != "allow" {
        return error_redirect(
            &redirect_uri,
            &issuer,
            "access_denied",
            "denied",
            state_echo.as_deref(),
        );
    }
    // Rebuild the authorize query from the posted fields and re-validate
    // against LIVE grants: hidden fields prove nothing. The page carries
    // no hidden scope copy, so the approved set is exactly the checked
    // boxes — one `scope` pair per checked box.
    let scope_raw = form
        .iter()
        .filter(|(k, _)| k == "scope")
        .map(|(_, v)| v.clone())
        .collect::<Vec<_>>()
        .join(" ");
    if scope_raw.split_whitespace().next().is_none() {
        // Approving nothing is a denial, not an empty grant.
        return error_redirect(
            &redirect_uri,
            &issuer,
            "access_denied",
            "no scopes approved",
            state_echo.as_deref(),
        );
    }
    let max_age_field = form
        .iter()
        .find(|(k, _)| k == "max_age")
        .map(|(_, v)| v.clone());
    let code_challenge = one("code_challenge");
    let code_challenge_method = one("code_challenge_method");
    let q = AuthorizeQuery {
        client_id: Some(client_id.clone()),
        redirect_uri: Some(redirect_uri.clone()),
        response_type: Some("code".to_string()),
        scope: Some(scope_raw.clone()),
        state: state_echo.clone(),
        code_challenge: Some(code_challenge.clone()),
        code_challenge_method: Some(code_challenge_method.clone()),
        resource: Some(one("resource")),
        prompt: None,
        max_age: max_age_field,
    };
    let held = match held_access(&state.pool, &access.principal_id).await {
        Ok(held) => held,
        Err(_) => return bad(StatusCode::SERVICE_UNAVAILABLE, "try again"),
    };
    let mut valid = match validate_authorize(&q, client, &held, &issuer) {
        Ok(valid) => valid,
        Err(res) => return *res,
    };
    if let Some(max_age) = valid.max_age {
        let master = match state.config.require_master_key() {
            Ok(master) => master,
            Err(_) => return bad(StatusCode::SERVICE_UNAVAILABLE, "try again"),
        };
        let token = one("auth_ref");
        let scope = one("auth_ref_scope");
        let scope_matches = !token.is_empty()
            && !scope.is_empty()
            && crate::identity::fresh_ref_scope_matches(
                &scope,
                "/oauth/authorize",
                &[
                    ("client_id", Some(client_id.as_str())),
                    ("redirect_uri", Some(redirect_uri.as_str())),
                    ("response_type", Some("code")),
                    ("state", state_echo.as_deref()),
                    ("code_challenge", Some(code_challenge.as_str())),
                    (
                        "code_challenge_method",
                        Some(code_challenge_method.as_str()),
                    ),
                ],
            );
        let ref_start = if !scope_matches {
            None
        } else {
            crate::identity::verify_fresh_ref_token(
                master,
                &issuer,
                crate::identity::OAUTH_AUTHORIZE_FLOW,
                &scope,
                max_age,
                &token,
            )
        };
        let fresh = ref_start.is_some()
            && crate::identity::auth_time_satisfies_max_age(
                access.auth_time,
                max_age,
                chrono::Utc::now(),
                ref_start,
            );
        if !fresh {
            return error_redirect(
                &redirect_uri,
                &issuer,
                "login_required",
                "max_age requires re-authentication",
                state_echo.as_deref(),
            );
        }
    }
    // The approved set is what the user left checked. "Requested" and
    // "approved" share one source (the checkboxes), so the binding
    // constraint is the live grants, re-read above. Anything beyond them
    // is a tampered form.
    let approved_offline = scope_raw
        .split_whitespace()
        .any(|w| w == oauth::OFFLINE_SCOPE);
    let mut approved: Vec<Scope> = Vec::new();
    for word in scope_raw.split_whitespace() {
        if word == oauth::OFFLINE_SCOPE {
            continue;
        }
        let Some(scope) = Scope::parse(word) else {
            return error_redirect(
                &redirect_uri,
                &issuer,
                "invalid_scope",
                "unknown scope",
                state_echo.as_deref(),
            );
        };
        if !approved.contains(&scope) {
            approved.push(scope);
        }
    }
    if approved.is_empty() {
        return error_redirect(
            &redirect_uri,
            &issuer,
            "access_denied",
            "no scopes approved",
            state_echo.as_deref(),
        );
    }
    if !grantable(&held, &approved, &valid.resource) {
        return error_redirect(
            &redirect_uri,
            &issuer,
            "invalid_scope",
            "beyond held grants",
            state_echo.as_deref(),
        );
    }
    valid.scopes = approved;
    valid.offline = approved_offline && valid.offline;
    mint_code_redirect(
        &state.pool,
        &access.principal_id,
        access.auth_time,
        &valid,
        &issuer,
    )
    .await
}

// ---------------------------------------------------------------------------
// Token endpoint (RFC 6749 §4.1.3 + RFC 6749 §6)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, utoipa::ToSchema)]
struct TokenForm {
    grant_type: Option<String>,
    code: Option<String>,
    redirect_uri: Option<String>,
    client_id: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
    scope: Option<String>,
    // RFC 8693 token exchange (GitHub Actions OIDC, stack spec §4.4): the
    // GitHub ID token and its type URI. Ignored by the other grants.
    subject_token: Option<String>,
    subject_token_type: Option<String>,
}
#[derive(Debug, Serialize, utoipa::ToSchema)]
struct TokenOk {
    access_token: String,
    token_type: String,
    expires_in: i64,
    scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth_time: Option<i64>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
struct RevokeForm {
    token: Option<String>,
    // RFC 7009 §2.1: hints are advisory; the endpoint tries the access
    // grant first either way, so the field is parsed and ignored.
    #[allow(dead_code)]
    token_type_hint: Option<String>,
}

fn token_err(status: StatusCode, error: &str, description: &str) -> Response {
    no_store(
        (
            status,
            Json(serde_json::json!({ "error": error, "error_description": description })),
        )
            .into_response(),
    )
}

fn refused(client_id: &str, outcome: &str) -> AuditEntry {
    AuditEntry {
        actor_id: client_id.to_string(),
        grant_id: String::new(),
        action: "oauth.token".to_string(),
        project_id: None,
        target_id: None,
        sha: None,
        scopes: Vec::new(),
        outcome: outcome.to_string(),
    }
}

#[utoipa::path(post, path = "/oauth/token", request_body = TokenForm, responses((status = 200, description = "Tokens issued", body = TokenOk), (status = 400, description = "OAuth error"), (status = 429, description = "Rate limited")))]
async fn token_endpoint(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: PeerIp,
    Form(form): Form<TokenForm>,
) -> Response {
    if TOKEN_LIMITER
        .decision(&client_ip(&headers, peer.0), Instant::now())
        .is_err()
    {
        return token_err(
            StatusCode::TOO_MANY_REQUESTS,
            "slow_down",
            "too many token requests",
        );
    }
    match form.grant_type.as_deref() {
        Some("authorization_code") => code_exchange(state, form).await,
        Some("refresh_token") => refresh_exchange(state, form).await,
        Some(oidc::EXCHANGE_GRANT_TYPE) => oidc_exchange(state, form).await,
        _ => token_err(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "grant_type must be authorization_code, refresh_token, or urn:ietf:params:oauth:grant-type:token-exchange",
        ),
    }
}

fn field_too_long(value: Option<&str>) -> bool {
    value.as_ref().is_some_and(|v| v.len() > 2048)
}

async fn code_exchange(state: AppState, form: TokenForm) -> Response {
    let client_id = form.client_id.clone().unwrap_or_default();
    let Some(client) = resolve_client(&state.pool, &state.config, &client_id).await else {
        return token_err(StatusCode::BAD_REQUEST, "invalid_client", "unknown client");
    };
    let (code, redirect_uri, verifier) = (
        form.code.clone().unwrap_or_default(),
        form.redirect_uri.clone().unwrap_or_default(),
        form.code_verifier.clone().unwrap_or_default(),
    );
    if code.is_empty() || redirect_uri.is_empty() || verifier.is_empty() {
        return token_err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "code, redirect_uri and code_verifier are required",
        );
    }
    if field_too_long(form.code.as_deref())
        || field_too_long(form.redirect_uri.as_deref())
        || field_too_long(form.code_verifier.as_deref())
    {
        return token_err(StatusCode::BAD_REQUEST, "invalid_request", "field too long");
    }
    let mut tx = match begin_immediate(&state.pool).await {
        Ok(tx) => tx,
        Err(_) => {
            return token_err(StatusCode::BAD_REQUEST, "invalid_grant", "try again");
        }
    };
    // Single flight: the consuming UPDATE runs first, so a concurrent
    // second presentation loses the race and reads `Consumed`. The handler
    // only commits on success — every refusal below rolls the consumption
    // back, so a verifier typo costs a retry, not the whole ceremony.
    let claimed = match oauth::claim_code(&mut tx, &code).await {
        Ok(view) => view,
        Err(oauth::ClaimError::Expired) => {
            let _ = write_audit(&mut *tx, &refused(&client_id, "refused_expired")).await;
            let _ = tx.rollback().await;
            return token_err(StatusCode::BAD_REQUEST, "invalid_grant", "code expired");
        }
        Err(oauth::ClaimError::Consumed) => {
            let _ = write_audit(&mut *tx, &refused(&client_id, "refused_consumed")).await;
            let _ = tx.rollback().await;
            return token_err(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "code already used",
            );
        }
        Err(_) => {
            let _ = write_audit(&mut *tx, &refused(&client_id, "refused_unknown")).await;
            let _ = tx.rollback().await;
            return token_err(StatusCode::BAD_REQUEST, "invalid_grant", "unknown code");
        }
    };
    let bad = |outcome: &str, description: &str| (outcome.to_string(), description.to_string());
    let failure: Option<(String, String)> = if claimed.client_id != client_id {
        Some(bad("refused_client", "code was issued to another client"))
    } else if claimed.redirect_uri != redirect_uri {
        Some(bad(
            "refused_redirect",
            "redirect_uri differs from the authorize request",
        ))
    } else if !oauth::pkce_verify(&verifier, &claimed.challenge) {
        Some(bad("refused_verifier", "code_verifier mismatch"))
    } else {
        None
    };
    if let Some((outcome, description)) = failure {
        let _ = write_audit(&mut *tx, &refused(&client_id, &outcome)).await;
        let _ = tx.rollback().await;
        return token_err(StatusCode::BAD_REQUEST, "invalid_grant", &description);
    }
    let offline = claimed.scopes.iter().any(|s| s == oauth::OFFLINE_SCOPE);
    if offline && !client.allow_refresh {
        let _ = write_audit(&mut *tx, &refused(&client_id, "refused_offline")).await;
        let _ = tx.rollback().await;
        return token_err(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "offline_access is not offered to this client",
        );
    }
    let real: Vec<Scope> = claimed
        .scopes
        .iter()
        .filter_map(|s| Scope::parse(s))
        .collect();
    if real.is_empty() {
        let _ = tx.rollback().await;
        return token_err(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "code carries no scope",
        );
    }
    // Grants may have shrunk since authorize: re-check against live holdings.
    // Minting a refresh family requires standing holdings (entitlements plus
    // non-expiring bearers) only: a short-lived bearer cannot create one.
    let held = match if offline {
        held_refresh_access(&state.pool, &claimed.principal_id).await
    } else {
        held_access(&state.pool, &claimed.principal_id).await
    } {
        Ok(held) => held,
        Err(_) => {
            let _ = tx.rollback().await;
            return token_err(StatusCode::BAD_REQUEST, "invalid_grant", "try again");
        }
    };
    if !grantable(&held, &real, &claimed.resource) {
        let _ = write_audit(&mut *tx, &refused(&client_id, "refused_scope")).await;
        let _ = tx.rollback().await;
        return token_err(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "grants changed since authorize",
        );
    }
    let words: Vec<String> = real.iter().map(|s| s.as_str().to_string()).collect();
    let label = format!(
        "oauth {}",
        client.display.chars().take(56).collect::<String>()
    );
    let expires_at =
        (chrono::Utc::now() + chrono::Duration::seconds(oauth::ACCESS_TTL_SECS)).to_rfc3339();
    let (meta, bearer) = match create_grant_with_origin(
        &mut *tx,
        &NewGrant {
            principal_id: claimed.principal_id.clone(),
            label,
            scopes: real.clone(),
            resource: claimed.resource.clone(),
            expires_at: Some(expires_at),
        },
        "oauth",
    )
    .await
    {
        Ok(pair) => pair,
        Err(_) => {
            let _ = tx.rollback().await;
            return token_err(StatusCode::BAD_REQUEST, "invalid_grant", "try again");
        }
    };
    let refresh_token = if offline {
        match oauth::mint_refresh_family(
            &mut tx,
            &NewRefresh {
                client_id: client.id.clone(),
                principal_id: claimed.principal_id.clone(),
                scopes: words.clone(),
                resource: claimed.resource.clone(),
                auth_time: claimed.auth_time,
            },
        )
        .await
        {
            Ok((_, token)) => Some(token),
            Err(_) => {
                let _ = tx.rollback().await;
                return token_err(StatusCode::BAD_REQUEST, "invalid_grant", "try again");
            }
        }
    } else {
        None
    };
    let (rtype, pid, tid) = claimed.resource.parts();
    let pid = pid.map(str::to_owned);
    let tid = tid.map(str::to_owned);
    let extra_scopes: &[&str] = if refresh_token.is_some() {
        &[oauth::OFFLINE_SCOPE]
    } else {
        &[]
    };
    let _ = write_audit_with_extra_scopes(
        &mut *tx,
        &AuditEntry {
            actor_id: claimed.principal_id.clone(),
            grant_id: meta.id.clone(),
            action: "oauth.issue".to_string(),
            project_id: if rtype == "instance" { None } else { pid },
            target_id: tid,
            sha: None,
            scopes: real.clone(),
            outcome: "ok".to_string(),
        },
        extra_scopes,
    )
    .await;
    if tx.commit().await.is_err() {
        return token_err(StatusCode::BAD_REQUEST, "invalid_grant", "try again");
    }
    no_store(
        (
            StatusCode::OK,
            Json(TokenOk {
                access_token: bearer,
                token_type: "Bearer".to_string(),
                expires_in: oauth::ACCESS_TTL_SECS,
                scope: words.join(" "),
                refresh_token,
                auth_time: Some(claimed.auth_time),
            }),
        )
            .into_response(),
    )
}

async fn refresh_exchange(state: AppState, form: TokenForm) -> Response {
    let client_id = form.client_id.clone().unwrap_or_default();
    let Some(client) = resolve_client(&state.pool, &state.config, &client_id).await else {
        return token_err(StatusCode::BAD_REQUEST, "invalid_client", "unknown client");
    };
    let presented = form.refresh_token.clone().unwrap_or_default();
    if presented.is_empty() {
        return token_err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "refresh_token is required",
        );
    }
    if field_too_long(form.refresh_token.as_deref()) {
        return token_err(StatusCode::BAD_REQUEST, "invalid_request", "field too long");
    }
    // Optional RFC 6749 §6 narrowing: the caller may ask for less than the
    // family carries, never more. `offline_access` is not an access scope
    // and is filtered out of the narrowing set, not refused.
    let narrowed: Option<Vec<Scope>> = match form.scope.as_deref() {
        None | Some("") => None,
        Some(raw) => {
            let mut scopes = Vec::new();
            for word in raw.split_whitespace() {
                if word == oauth::OFFLINE_SCOPE {
                    continue;
                }
                let Some(scope) = Scope::parse(word) else {
                    return token_err(StatusCode::BAD_REQUEST, "invalid_scope", "unknown scope");
                };
                if !scopes.contains(&scope) {
                    scopes.push(scope);
                }
            }
            Some(scopes)
        }
    };
    let mut tx = match begin_immediate(&state.pool).await {
        Ok(tx) => tx,
        Err(_) => {
            return token_err(StatusCode::BAD_REQUEST, "invalid_grant", "try again");
        }
    };
    let used = match oauth::use_refresh(&mut tx, &presented, &client_id).await {
        Ok(used) => used,
        Err(oauth::RefreshError::Reused) => {
            // `use_refresh` already revoked the family inside the
            // transaction: commit the kill, then report invalid_grant.
            let outcome = "refused_reused";
            let _ = write_audit(
                &mut *tx,
                &AuditEntry {
                    actor_id: client_id.clone(),
                    grant_id: String::new(),
                    action: "oauth.reuse_kill".to_string(),
                    project_id: None,
                    target_id: None,
                    sha: None,
                    scopes: Vec::new(),
                    outcome: outcome.to_string(),
                },
            )
            .await;
            let _ = tx.commit().await;
            return token_err(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "refresh token already used",
            );
        }
        Err(oauth::RefreshError::Expired) => {
            let _ = write_audit(&mut *tx, &refused(&client_id, "refused_expired")).await;
            let _ = tx.rollback().await;
            return token_err(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "refresh token expired",
            );
        }
        Err(oauth::RefreshError::WrongClient) => {
            let _ = write_audit(&mut *tx, &refused(&client_id, "refused_client")).await;
            let _ = tx.rollback().await;
            return token_err(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "refresh token belongs to another client",
            );
        }
        Err(oauth::RefreshError::Revoked) => {
            let _ = write_audit(&mut *tx, &refused(&client_id, "refused_revoked")).await;
            let _ = tx.rollback().await;
            return token_err(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "refresh token revoked",
            );
        }
        Err(oauth::RefreshError::Unknown) => {
            let _ = write_audit(&mut *tx, &refused(&client_id, "refused_unknown")).await;
            let _ = tx.rollback().await;
            return token_err(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "unknown refresh token",
            );
        }
    };
    let stored: Vec<Scope> = used.scopes.iter().filter_map(|s| Scope::parse(s)).collect();
    let effective: Vec<Scope> = match narrowed {
        Some(wanted) => {
            if !wanted.iter().all(|s| stored.contains(s)) {
                let _ = write_audit(&mut *tx, &refused(&client_id, "refused_scope")).await;
                let _ = tx.rollback().await;
                return token_err(
                    StatusCode::BAD_REQUEST,
                    "invalid_scope",
                    "beyond the granted scope",
                );
            }
            wanted
        }
        None => stored.clone(),
    };
    if effective.is_empty() {
        let _ = write_audit(&mut *tx, &refused(&client_id, "refused_scope")).await;
        let _ = tx.rollback().await;
        return token_err(StatusCode::BAD_REQUEST, "invalid_scope", "no scope left");
    }
    // Rotation requires standing holdings (entitlements plus non-expiring
    // bearers): a prior 15-minute access bearer cannot keep the family alive.
    let held = match held_refresh_access(&state.pool, &used.principal_id).await {
        Ok(held) => held,
        Err(_) => {
            let _ = tx.rollback().await;
            return token_err(StatusCode::BAD_REQUEST, "invalid_grant", "try again");
        }
    };
    if !grantable(&held, &effective, &used.resource) {
        let _ = write_audit(&mut *tx, &refused(&client_id, "refused_scope")).await;
        let _ = tx.rollback().await;
        return token_err(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "grants changed since consent",
        );
    }
    let words: Vec<String> = effective.iter().map(|s| s.as_str().to_string()).collect();
    let label = format!(
        "oauth {}",
        client.display.chars().take(56).collect::<String>()
    );
    let expires_at =
        (chrono::Utc::now() + chrono::Duration::seconds(oauth::ACCESS_TTL_SECS)).to_rfc3339();
    let (meta, bearer) = match create_grant_with_origin(
        &mut *tx,
        &NewGrant {
            principal_id: used.principal_id.clone(),
            label,
            scopes: effective.clone(),
            resource: used.resource.clone(),
            expires_at: Some(expires_at),
        },
        "oauth",
    )
    .await
    {
        Ok(pair) => pair,
        Err(_) => {
            let _ = tx.rollback().await;
            return token_err(StatusCode::BAD_REQUEST, "invalid_grant", "try again");
        }
    };
    // Rotation: the next refresh token carries the (possibly narrowed)
    // effective scopes in the same family.
    let (family_id, next) = match oauth::mint_refresh_in_family(
        &mut tx,
        &used.family_id,
        &NewRefresh {
            client_id: client.id.clone(),
            principal_id: used.principal_id.clone(),
            scopes: words.clone(),
            resource: used.resource.clone(),
            auth_time: used.auth_time,
        },
    )
    .await
    {
        Ok(pair) => pair,
        Err(_) => {
            let _ = tx.rollback().await;
            return token_err(StatusCode::BAD_REQUEST, "invalid_grant", "try again");
        }
    };
    let _ = family_id;
    let (rtype, pid, tid) = used.resource.parts();
    let pid = pid.map(str::to_owned);
    let tid = tid.map(str::to_owned);
    let _ = write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: used.principal_id.clone(),
            grant_id: meta.id.clone(),
            action: "oauth.refresh".to_string(),
            project_id: if rtype == "instance" { None } else { pid },
            target_id: tid,
            sha: None,
            scopes: effective.clone(),
            outcome: "ok".to_string(),
        },
    )
    .await;
    if tx.commit().await.is_err() {
        return token_err(StatusCode::BAD_REQUEST, "invalid_grant", "try again");
    }
    no_store(
        (
            StatusCode::OK,
            Json(TokenOk {
                access_token: bearer,
                token_type: "Bearer".to_string(),
                expires_in: oauth::ACCESS_TTL_SECS,
                scope: words.join(" "),
                refresh_token: Some(next),
                auth_time: Some(used.auth_time),
            }),
        )
            .into_response(),
    )
}

// ---------------------------------------------------------------------------
// Revocation (RFC 7009): always 200; unresolvable tokens audit and pass.
// ---------------------------------------------------------------------------

#[utoipa::path(post, path = "/oauth/revoke", request_body = RevokeForm, responses((status = 200, description = "Revocation accepted"), (status = 429, description = "Rate limited")))]
async fn revoke_endpoint(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: PeerIp,
    Form(form): Form<RevokeForm>,
) -> Response {
    if TOKEN_LIMITER
        .decision(&client_ip(&headers, peer.0), Instant::now())
        .is_err()
    {
        return token_err(
            StatusCode::TOO_MANY_REQUESTS,
            "slow_down",
            "too many revocation requests",
        );
    }
    let token = form.token.clone().unwrap_or_default();
    if token.is_empty() || token.len() > 2048 {
        return no_store((StatusCode::OK, Json(serde_json::json!({}))).into_response());
    }
    let mut tx = match begin_immediate(&state.pool).await {
        Ok(tx) => tx,
        Err(_) => return no_store((StatusCode::OK, Json(serde_json::json!({}))).into_response()),
    };
    // Access bearer first: resolve by digest and revoke in the same
    // transaction, so the audit row and the kill commit together.
    if let Some((grant_id, principal_id)) =
        revoke_grant_by_digest(&mut tx, &bearer_digest(token.trim()))
            .await
            .unwrap_or(None)
    {
        let _ = write_audit(
            &mut *tx,
            &AuditEntry {
                actor_id: principal_id,
                grant_id,
                action: "oauth.revoke".to_string(),
                project_id: None,
                target_id: None,
                sha: None,
                scopes: Vec::new(),
                outcome: "ok".to_string(),
            },
        )
        .await;
        let _ = tx.commit().await;
        return no_store((StatusCode::OK, Json(serde_json::json!({}))).into_response());
    }
    // Then the refresh family: a presented live token revokes the whole
    // family; anything else audits and passes. The store takes the raw
    // token and hashes once — passing the digest would hash twice and
    // silently miss.
    let digest = bearer_digest(token.trim());
    let owner = oauth::refresh_owner(&mut tx, &digest).await.unwrap_or(None);
    if owner.is_some() {
        let _ = oauth::revoke_refresh_family(&mut tx, token.trim()).await;
    }
    if let Some((_, principal_id)) = owner {
        let _ = write_audit(
            &mut *tx,
            &AuditEntry {
                actor_id: principal_id,
                grant_id: String::new(),
                action: "oauth.revoke".to_string(),
                project_id: None,
                target_id: None,
                sha: None,
                scopes: Vec::new(),
                outcome: "ok".to_string(),
            },
        )
        .await;
    } else {
        let _ = write_audit(
            &mut *tx,
            &AuditEntry {
                actor_id: "unknown".to_string(),
                grant_id: String::new(),
                action: "oauth.revoke".to_string(),
                project_id: None,
                target_id: None,
                sha: None,
                scopes: Vec::new(),
                outcome: "refused_unknown".to_string(),
            },
        )
        .await;
    }
    let _ = tx.commit().await;
    no_store((StatusCode::OK, Json(serde_json::json!({}))).into_response())
}

// ---------------------------------------------------------------------------
// GitHub Actions OIDC token exchange (stack spec §4.4 Machines)
// ---------------------------------------------------------------------------

/// Every exchange failure — malformed token, unknown kid, bad signature,
/// expired or mis-audienced token, no matching policy, database hiccup —
/// reads as this one generic `invalid_grant`. The specific reason stays
/// server-side (fixed-word audit outcomes), so responses never oracle
/// which check failed.
fn exchange_err() -> Response {
    token_err(
        StatusCode::BAD_REQUEST,
        "invalid_grant",
        "token exchange failed",
    )
}

/// `POST /oauth/token` with the RFC 8693 token-exchange grant: the
/// unverified `iss` decides the trust root — GitHub's issuer takes the
/// GitHub policy path, any other issuer takes the recorded workload
/// identity path. Both verify fully before minting, and every failure on
/// either path reads as the same generic `invalid_grant`.
async fn oidc_exchange(state: AppState, form: TokenForm) -> Response {
    let token = form.subject_token.unwrap_or_default();
    if !matches!(
        form.subject_token_type.as_deref(),
        Some(oidc::ID_TOKEN_TYPE) | Some(oidc::JWT_TOKEN_TYPE)
    ) || token.is_empty()
        || token.len() > oidc::MAX_TOKEN_BYTES
    {
        return exchange_err();
    }
    match oidc::peek_issuer(&token).as_deref() {
        Some(issuer) if issuer == oidc::GITHUB_ISSUER => {
            oidc_exchange_with_issuer(
                state,
                Some(token),
                form.subject_token_type,
                oidc::GITHUB_ISSUER,
            )
            .await
        }
        _ => workload_exchange(state, token).await,
    }
}

/// The workload leg of the token exchange: verify a Cello worker JWT
/// against the issuing project's recorded identity (see
/// `authority::oidc`) and mint a project-scoped grant of at most
/// `min(token remaining, 1 hour)`. The `jti` lands in the same
/// transaction, so a replayed token loses the race to the first mint.
async fn workload_exchange(state: AppState, token: String) -> Response {
    let audience = state.config.public_api_origin();
    let now_unix = chrono::Utc::now().timestamp();
    let (policy, claims, app_id, ttl) =
        match oidc::run_workload_exchange(&state.pool, &token, &audience, now_unix).await {
            Ok(found) => found,
            Err(()) => return exchange_err(),
        };
    // Verify → insert `jti` → mint + audit in one `BEGIN IMMEDIATE`
    // transaction: a replay racing the first mint blocks on the write
    // lock, then violates the primary key and refuses.
    let mut tx = match begin_immediate(&state.pool).await {
        Err(_) => return exchange_err(),
        Ok(tx) => tx,
    };
    if let Err(e) = oidc::insert_workload_jti(&mut *tx, &claims.jti, claims.exp).await {
        tracing::warn!(error = format!("{e:#}"), "workload jti insert refused");
        let _ = tx.rollback().await;
        return exchange_err();
    }
    let (meta, bearer) = match oidc::mint_workload_grant(&mut *tx, &policy, ttl).await {
        Ok(pair) => pair,
        Err(_) => return exchange_err(),
    };
    let _ = write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: format!("workload:{app_id}"),
            grant_id: meta.id.clone(),
            action: "oauth.token".to_string(),
            project_id: Some(app_id),
            target_id: None,
            sha: None,
            scopes: policy.scopes.clone(),
            outcome: oidc::audit_workload_outcome_for(&claims),
        },
    )
    .await;
    if tx.commit().await.is_err() {
        return exchange_err();
    }
    state.state_sync.mark_dirty();
    let scope = policy
        .scopes
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    no_store(
        Json(TokenOk {
            access_token: bearer,
            token_type: "Bearer".to_string(),
            expires_in: ttl,
            scope,
            refresh_token: None,
            auth_time: None,
        })
        .into_response(),
    )
}

/// The exchange against an explicit issuer: production passes
/// [`oidc::GITHUB_ISSUER`]; tests pass a local test issuer serving
/// discovery + JWKS. Same checks either way.
async fn oidc_exchange_with_issuer(
    state: AppState,
    subject_token: Option<String>,
    subject_token_type: Option<String>,
    issuer: &str,
) -> Response {
    let type_ok = matches!(
        subject_token_type.as_deref(),
        Some(oidc::ID_TOKEN_TYPE) | Some(oidc::JWT_TOKEN_TYPE)
    );
    let token = subject_token.unwrap_or_default();
    if !type_ok || token.is_empty() || token.len() > oidc::MAX_TOKEN_BYTES {
        return exchange_err();
    }
    let audience = state.config.public_api_origin();
    let now_unix = chrono::Utc::now().timestamp();
    let (policy, claims) =
        match oidc::run_exchange(&state.pool, issuer, &audience, &token, now_unix).await {
            Ok(found) => found,
            Err(()) => return exchange_err(),
        };
    // Verify → match → mint + audit in one `BEGIN IMMEDIATE` transaction: a
    // policy deleted mid-exchange resolves zero rows above and never
    // reaches this mint.
    let mut tx = match begin_immediate(&state.pool).await {
        Ok(tx) => tx,
        Err(_) => return exchange_err(),
    };
    let (meta, bearer) = match oidc::mint_exchange_grant(&mut *tx, &policy).await {
        Ok(pair) => pair,
        Err(_) => return exchange_err(),
    };
    let (_, project_id, target_id) = policy.resource.parts();
    let _ = write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: format!("gha:{}", claims.repository),
            grant_id: meta.id.clone(),
            action: "oauth.token".to_string(),
            project_id: project_id.map(str::to_owned),
            target_id: target_id.map(str::to_owned),
            sha: claims.sha.clone(),
            scopes: policy.scopes.clone(),
            outcome: oidc::audit_outcome_for(&claims),
        },
    )
    .await;
    if tx.commit().await.is_err() {
        return exchange_err();
    }
    state.state_sync.mark_dirty();
    let scope = policy
        .scopes
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    no_store(
        Json(TokenOk {
            access_token: bearer,
            token_type: "Bearer".to_string(),
            expires_in: oidc::EXCHANGE_TTL_SECS,
            scope,
            refresh_token: None,
            auth_time: None,
        })
        .into_response(),
    )
}

// ---------------------------------------------------------------------------
// OIDC trust policies (`instance:admin` bearer grants)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, utoipa::ToSchema)]
struct TrustPolicyRequest {
    repository: String,
    repository_id: Option<i64>,
    ref_pattern: Option<String>,
    environment_pattern: Option<String>,
    job_workflow_ref_pattern: Option<String>,
    scopes: Vec<String>,
    #[serde(rename = "type")]
    resource_type: String,
    project_id: Option<String>,
    target_id: Option<String>,
    label: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
struct TrustPolicyResponse {
    id: String,
    principal_id: String,
    label: String,
    repository: String,
    repository_id: Option<i64>,
    ref_pattern: Option<String>,
    environment_pattern: Option<String>,
    job_workflow_ref_pattern: Option<String>,
    scopes: Vec<String>,
    #[serde(rename = "type")]
    resource_type: String,
    project_id: Option<String>,
    target_id: Option<String>,
    created_at: String,
}

fn trust_response(policy: &oidc::TrustPolicy) -> TrustPolicyResponse {
    let (resource_type, project_id, target_id) = policy.resource.parts();
    TrustPolicyResponse {
        id: policy.id.clone(),
        principal_id: policy.principal_id.clone(),
        label: policy.label.clone(),
        repository: policy.repository.clone(),
        repository_id: policy.repository_id,
        ref_pattern: policy.ref_pattern.clone(),
        environment_pattern: policy.environment_pattern.clone(),
        job_workflow_ref_pattern: policy.job_workflow_ref_pattern.clone(),
        scopes: policy
            .scopes
            .iter()
            .map(|s| s.as_str().to_string())
            .collect(),
        resource_type: resource_type.to_string(),
        project_id: project_id.map(str::to_owned),
        target_id: target_id.map(str::to_owned),
        created_at: policy.created_at.clone(),
    }
}

/// `POST /api/v1/oidc-trust`: register which repository may exchange GitHub ID
/// tokens for short-lived grants (`instance:admin` only). The policy's
/// scopes must sit inside what the creating admin holds — an admin cannot
/// delegate what they do not hold.
#[utoipa::path(
    post,
    path = "/api/v1/oidc-trust",
    request_body = TrustPolicyRequest,
    responses(
        (status = 201, description = "Trust policy registered", body = TrustPolicyResponse),
        (status = 400, description = "Malformed repository, pattern, scope, or resource", body = AuthError),
        (status = 401, description = "No live grant", body = AuthError),
        (status = 403, description = "Caller is not an instance admin or the policy exceeds their grant", body = AuthError),
        (status = 503, description = "Runner authority unavailable", body = AuthError)
    ),
    security(("grant" = []))
)]
async fn create_trust_policy(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Json(body): Json<TrustPolicyRequest>,
) -> Response {
    // The creating admin's held union (entitlements + live bearers) decides
    // the ceiling — never just the bearer that authorized this call.
    let held_admin = match held_access(&state.pool, &access.principal_id).await {
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "oidc trust holds lookup unavailable"
            );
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
            "Trust policies require an instance admin grant",
            None,
        );
    }
    let scopes = match parse_scope_list(&body.scopes) {
        Err(()) => {
            return deny(
                StatusCode::BAD_REQUEST,
                "invalid_trust",
                "Unknown scope; valid scopes are project:read, project:preview, project:replay, project:deploy, project:data:read, project:data:write, project:sandbox",
                None,
            );
        }
        Ok(scopes) => scopes,
    };
    let Some(resource) = resource_from_wire(
        &body.resource_type,
        body.project_id.clone(),
        body.target_id.clone(),
    ) else {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_trust",
            "Malformed resource: project takes project_id, target takes both",
            None,
        );
    };
    let label = body.label.clone().unwrap_or_default();
    if label.len() > 128 {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_trust",
            "label must be 128 characters or fewer",
            None,
        );
    }
    let candidate = oidc::NewTrustPolicy {
        principal_id: String::new(),
        label,
        repository: body.repository.clone(),
        repository_id: body.repository_id,
        ref_pattern: body.ref_pattern.clone(),
        environment_pattern: body.environment_pattern.clone(),
        job_workflow_ref_pattern: body.job_workflow_ref_pattern.clone(),
        scopes,
        resource,
    };
    if let Err(reason) = oidc::validate_new_policy(&candidate) {
        return deny(StatusCode::BAD_REQUEST, "invalid_trust", reason, None);
    }
    // Exactness invariant: every policy scope must be allowed by what the
    // creating admin holds on the policy resource.
    if !oidc::scopes_within_held(&candidate.scopes, &candidate.resource, &held_admin) {
        return deny(
            StatusCode::FORBIDDEN,
            "trust_exceeds_grant",
            "A policy cannot grant more than the creating admin holds",
            None,
        );
    }
    let mut tx = match begin_immediate(&state.pool).await {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "oidc trust create unavailable");
            return db_unavailable();
        }
        Ok(tx) => tx,
    };
    let principal_id = match oidc::ensure_ci_principal(&mut tx, &candidate.repository).await {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "oidc trust principal unavailable");
            return db_unavailable();
        }
        Ok(id) => id,
    };
    let created = match oidc::create_policy(
        &mut tx,
        &oidc::NewTrustPolicy {
            principal_id,
            ..candidate
        },
    )
    .await
    {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "oidc trust create unavailable");
            return db_unavailable();
        }
        Ok(created) => created,
    };
    let (_, project_id, target_id) = created.resource.parts();
    let _ = write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "oidc-trust.create".to_string(),
            project_id: project_id.map(str::to_owned),
            target_id: target_id.map(str::to_owned),
            sha: None,
            scopes: created.scopes.clone(),
            outcome: "ok".to_string(),
        },
    )
    .await;
    if tx.commit().await.is_err() {
        return db_unavailable();
    }
    state.state_sync.mark_dirty();
    no_store((StatusCode::CREATED, Json(trust_response(&created))).into_response())
}

/// `GET /api/v1/oidc-trust`: every registered policy, newest first
/// (`instance:admin` bearer). Policies hold no secrets.
#[utoipa::path(
    get,
    path = "/api/v1/oidc-trust",
    responses(
        (status = 200, description = "Trust policy list, newest first", body = Vec<TrustPolicyResponse>),
        (status = 401, description = "No live grant", body = AuthError),
        (status = 403, description = "Caller is not an instance admin", body = AuthError),
        (status = 503, description = "Runner authority unavailable", body = AuthError)
    ),
    security(("grant" = []))
)]
async fn list_trust_policies(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
) -> Response {
    if !access.allows(Scope::InstanceAdmin, None, None) {
        return deny(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Trust policies require an instance admin grant",
            None,
        );
    }
    let policies = match oidc::list_policies(&state.pool).await {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "oidc trust list unavailable");
            return db_unavailable();
        }
        Ok(policies) => policies,
    };
    no_store(Json(policies.iter().map(trust_response).collect::<Vec<_>>()).into_response())
}

/// `DELETE /api/v1/oidc-trust/{id}`: drop a policy (`instance:admin` bearer).
/// In-flight exchanges that already matched still mint; new exchanges
/// resolve zero rows and read as `invalid_grant`.
#[utoipa::path(
    delete,
    path = "/api/v1/oidc-trust/{id}",
    params(("id" = String, Path, description = "Trust policy id")),
    responses(
        (status = 200, description = "Trust policy removed", body = AuthError),
        (status = 401, description = "No live grant", body = AuthError),
        (status = 403, description = "Caller is not an instance admin", body = AuthError),
        (status = 404, description = "Unknown policy", body = AuthError),
        (status = 503, description = "Runner authority unavailable", body = AuthError)
    ),
    security(("grant" = []))
)]
async fn delete_trust_policy(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Response {
    if !access.allows(Scope::InstanceAdmin, None, None) {
        return deny(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Trust policies require an instance admin grant",
            None,
        );
    }
    if id.is_empty() || id.len() > 128 {
        return deny(StatusCode::NOT_FOUND, "not_found", "Unknown policy", None);
    }
    let mut tx = match begin_immediate(&state.pool).await {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "oidc trust remove unavailable");
            return db_unavailable();
        }
        Ok(tx) => tx,
    };
    if !matches!(oidc::delete_policy(&mut tx, &id).await, Ok(true)) {
        let _ = tx.rollback().await;
        return deny(StatusCode::NOT_FOUND, "not_found", "Unknown policy", None);
    }
    let _ = write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "oidc-trust.remove".to_string(),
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
    no_store(Json(serde_json::json!({ "removed": id })).into_response())
}

// ---------------------------------------------------------------------------
// Workload trust policies (`instance:admin` bearer grants)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, utoipa::ToSchema)]
struct WorkloadPolicyRequest {
    project_id: String,
    scopes: Vec<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
struct WorkloadPolicyResponse {
    id: String,
    principal_id: String,
    project_id: String,
    scopes: Vec<String>,
    created_at: String,
}

fn workload_response(policy: &oidc::WorkloadPolicy) -> WorkloadPolicyResponse {
    WorkloadPolicyResponse {
        id: policy.id.clone(),
        principal_id: policy.principal_id.clone(),
        project_id: policy.project_id.clone(),
        scopes: policy
            .scopes
            .iter()
            .map(|s| s.as_str().to_string())
            .collect(),
        created_at: policy.created_at.clone(),
    }
}

/// `POST /api/v1/workload-trust`: register (or replace) the project policy
/// that lets the project's Cello workers exchange their JWTs for
/// short-lived project grants (`instance:admin` only). No row is the
/// default, and the default refuses — a project exchanges nothing until an
/// operator registers it. The policy's scopes must sit inside what the
/// creating admin holds on the project — an admin cannot delegate what
/// they do not hold.
#[utoipa::path(
    post,
    path = "/api/v1/workload-trust",
    request_body = WorkloadPolicyRequest,
    responses(
        (status = 201, description = "Workload policy registered (created or replaced)", body = WorkloadPolicyResponse),
        (status = 400, description = "Malformed project, scope, or unknown project", body = AuthError),
        (status = 401, description = "No live grant", body = AuthError),
        (status = 403, description = "Caller is not an instance admin or the policy exceeds their grant", body = AuthError),
        (status = 503, description = "Runner authority unavailable", body = AuthError)
    ),
    security(("grant" = []))
)]
async fn create_workload_policy(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Json(body): Json<WorkloadPolicyRequest>,
) -> Response {
    // The creating admin's held union (entitlements + live bearers) decides
    // the ceiling — never just the bearer that authorized this call.
    let held_admin = match held_access(&state.pool, &access.principal_id).await {
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "workload trust holds lookup unavailable"
            );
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
            "Workload policies require an instance admin grant",
            None,
        );
    }
    let project_id = body.project_id.trim().to_string();
    if project_id.is_empty() || project_id.len() > 128 {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_trust",
            "project_id must be 1-128 characters",
            None,
        );
    }
    if crate::db::get_app(&state.pool, &project_id)
        .await
        .map(|app| app.is_none())
        .unwrap_or(true)
    {
        return deny(
            StatusCode::BAD_REQUEST,
            "invalid_trust",
            "Unknown project",
            None,
        );
    }
    let scopes = match parse_scope_list(&body.scopes) {
        Err(()) => {
            return deny(
                StatusCode::BAD_REQUEST,
                "invalid_trust",
                "Unknown scope; valid scopes are project:read, project:preview, project:replay, project:deploy, project:data:read, project:data:write, project:sandbox",
                None,
            );
        }
        Ok(scopes) => scopes,
    };
    let resource = Resource::Project {
        project_id: project_id.clone(),
    };
    let candidate = oidc::NewWorkloadPolicy {
        project_id: project_id.clone(),
        scopes,
    };
    if let Err(reason) = oidc::validate_new_workload_policy(&candidate) {
        return deny(StatusCode::BAD_REQUEST, "invalid_trust", reason, None);
    }
    // Exactness invariant: every policy scope must be allowed by what the
    // creating admin holds on the project.
    if !oidc::scopes_within_held(&candidate.scopes, &resource, &held_admin) {
        return deny(
            StatusCode::FORBIDDEN,
            "trust_exceeds_grant",
            "A policy cannot grant more than the creating admin holds",
            None,
        );
    }
    let mut tx = match begin_immediate(&state.pool).await {
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "workload trust create unavailable"
            );
            return db_unavailable();
        }
        Ok(tx) => tx,
    };
    let principal_id = match oidc::ensure_workload_principal(&mut tx, &project_id).await {
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "workload trust principal unavailable"
            );
            return db_unavailable();
        }
        Ok(id) => id,
    };
    let created = match oidc::upsert_workload_policy(&mut tx, &candidate, &principal_id).await {
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "workload trust create unavailable"
            );
            return db_unavailable();
        }
        Ok(created) => created,
    };
    let _ = write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "workload-trust.create".to_string(),
            project_id: Some(project_id),
            target_id: None,
            sha: None,
            scopes: created.scopes.clone(),
            outcome: "ok".to_string(),
        },
    )
    .await;
    if tx.commit().await.is_err() {
        return db_unavailable();
    }
    state.state_sync.mark_dirty();
    no_store((StatusCode::CREATED, Json(workload_response(&created))).into_response())
}

/// `GET /api/v1/workload-trust`: every registered project policy, newest
/// first (`instance:admin` bearer). Policies hold no secrets.
#[utoipa::path(
    get,
    path = "/api/v1/workload-trust",
    responses(
        (status = 200, description = "Workload policy list, newest first", body = Vec<WorkloadPolicyResponse>),
        (status = 401, description = "No live grant", body = AuthError),
        (status = 403, description = "Caller is not an instance admin", body = AuthError),
        (status = 503, description = "Runner authority unavailable", body = AuthError)
    ),
    security(("grant" = []))
)]
async fn list_workload_policies(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
) -> Response {
    if !access.allows(Scope::InstanceAdmin, None, None) {
        return deny(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Workload policies require an instance admin grant",
            None,
        );
    }
    let policies = match oidc::list_workload_policies(&state.pool).await {
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "workload trust list unavailable");
            return db_unavailable();
        }
        Ok(policies) => policies,
    };
    no_store(Json(policies.iter().map(workload_response).collect::<Vec<_>>()).into_response())
}

/// `DELETE /api/v1/workload-trust/{id}`: drop a project policy
/// (`instance:admin` bearer). In-flight exchanges that already matched
/// still mint; new exchanges resolve no policy and read as
/// `invalid_grant`.
#[utoipa::path(
    delete,
    path = "/api/v1/workload-trust/{id}",
    params(("id" = String, Path, description = "Workload policy id")),
    responses(
        (status = 200, description = "Workload policy removed", body = AuthError),
        (status = 401, description = "No live grant", body = AuthError),
        (status = 403, description = "Caller is not an instance admin", body = AuthError),
        (status = 404, description = "Unknown policy", body = AuthError),
        (status = 503, description = "Runner authority unavailable", body = AuthError)
    ),
    security(("grant" = []))
)]
async fn delete_workload_policy(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> Response {
    if !access.allows(Scope::InstanceAdmin, None, None) {
        return deny(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Workload policies require an instance admin grant",
            None,
        );
    }
    if id.is_empty() || id.len() > 128 {
        return deny(StatusCode::NOT_FOUND, "not_found", "Unknown policy", None);
    }
    let mut tx = match begin_immediate(&state.pool).await {
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "workload trust remove unavailable"
            );
            return db_unavailable();
        }
        Ok(tx) => tx,
    };
    if !matches!(oidc::delete_workload_policy(&mut tx, &id).await, Ok(true)) {
        let _ = tx.rollback().await;
        return deny(StatusCode::NOT_FOUND, "not_found", "Unknown policy", None);
    }
    let _ = write_audit(
        &mut *tx,
        &AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "workload-trust.remove".to_string(),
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
    no_store(Json(serde_json::json!({ "removed": id })).into_response())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::create_grant;
    use crate::models::new_id;
    use tower::ServiceExt;

    const ORIGIN: &str = "http://api.localhost:9080";

    async fn seed_admin(h: &Harness) -> (String, String) {
        let id = new_id();
        crate::authority::create_principal(&h.state.pool, &id, "operator", "test-op")
            .await
            .expect("principal");
        crate::authority::operator::link_test_identity(&h.state.pool, &id).await;
        crate::authority::create_entitlement(
            &h.state.pool,
            &crate::authority::NewEntitlement {
                principal_id: id.clone(),
                label: "test".to_string(),
                scopes: vec![Scope::InstanceAdmin],
                resource: Resource::Instance,
            },
        )
        .await
        .expect("entitlement");
        let (_sid, token) = crate::authority::create_session(
            &h.state.pool,
            &id,
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        .expect("session");
        (id, format!("{}={token}", crate::authority::SESSION_COOKIE))
    }

    async fn seed_bare(h: &Harness) -> (String, String) {
        let id = new_id();
        crate::authority::create_principal(&h.state.pool, &id, "operator", "bare-op")
            .await
            .expect("principal");
        crate::authority::operator::link_test_identity(&h.state.pool, &id).await;
        let (_sid, token) = crate::authority::create_session(
            &h.state.pool,
            &id,
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        .expect("session");
        (id, format!("{}={token}", crate::authority::SESSION_COOKIE))
    }

    async fn seed_reader(h: &Harness) -> (String, String, String) {
        let id = new_id();
        crate::authority::create_principal(&h.state.pool, &id, "operator", "read-op")
            .await
            .expect("principal");
        crate::authority::operator::link_test_identity(&h.state.pool, &id).await;
        let entitlement = crate::authority::create_entitlement(
            &h.state.pool,
            &crate::authority::NewEntitlement {
                principal_id: id.clone(),
                label: "read".to_string(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Instance,
            },
        )
        .await
        .expect("entitlement");
        let (_sid, token) = crate::authority::create_session(
            &h.state.pool,
            &id,
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        .expect("session");
        (
            id,
            format!("{}={token}", crate::authority::SESSION_COOKIE),
            entitlement.id,
        )
    }

    const DASH_ORIGIN: &str = "https://app.noite.now";

    async fn req(
        h: &Harness,
        method: &str,
        uri: &str,
        cookie: Option<&str>,
        form: Option<&str>,
        origin: &str,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut builder = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(header::ORIGIN, origin)
            .header(header::REFERER, format!("{origin}/"));
        if let Some(c) = cookie {
            builder = builder.header(header::COOKIE, c);
        }
        let body = match form {
            Some(f) => {
                builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
                axum::body::Body::from(f.to_string())
            }
            None => axum::body::Body::empty(),
        };
        let res = h
            .router
            .clone()
            .oneshot(builder.body(body).expect("request"))
            .await
            .expect("response");
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .expect("body")
            .to_vec();
        (status, headers, bytes)
    }

    fn location(headers: &HeaderMap) -> String {
        headers
            .get(header::LOCATION)
            .expect("location")
            .to_str()
            .expect("ascii")
            .to_string()
    }

    fn query_param(loc: &str, key: &str) -> Option<String> {
        let q = loc.split('?').nth(1)?;
        q.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            (k == key).then(|| v.to_string())
        })
    }

    fn challenge_for(verifier: &str) -> String {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine as _;
        use sha2::{Digest, Sha256};
        URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
    }

    fn form_body(pairs: &[(&str, &str)]) -> String {
        pairs
            .iter()
            .map(|(k, v)| format!("{k}={}", enc(v)))
            .collect::<Vec<_>>()
            .join("&")
    }

    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk-dBjftJeZ4CVP12";

    async fn first_party_offline_refresh_token(h: &Harness, cookie: &str, state: &str) -> String {
        let client_id = oauth::FIRST_PARTY_CLIENT_ID;
        let redirect = "https://app.noite.now/oauth/callback";
        let challenge = challenge_for(VERIFIER);
        let authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(client_id),
            enc(redirect),
            enc("project:read offline_access"),
            enc(state),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, _, _) = req(h, "GET", &authz, Some(cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        let (status, headers, _) = req(
            h,
            "POST",
            "/oauth/consent",
            Some(cookie),
            Some(&form_body(&[
                ("client_id", client_id),
                ("redirect_uri", redirect),
                ("scope", "project:read"),
                ("scope", "offline_access"),
                ("state", state),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("resource", "noite:instance"),
                ("decision", "allow"),
            ])),
            ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        let code = query_param(&location(&headers), "code").expect("code");
        let (status, _, body) = req(
            h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", redirect),
                ("client_id", client_id),
                ("code_verifier", VERIFIER),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let tokens: serde_json::Value = serde_json::from_slice(&body).expect("json");
        tokens["refresh_token"]
            .as_str()
            .expect("refresh token")
            .to_string()
    }

    #[tokio::test]
    async fn oauth_tokens_carry_auth_time_and_preserve_it_on_refresh() {
        let h = Harness::new().await;
        let (_principal, cookie) = seed_admin(&h).await;
        let session_token = cookie
            .strip_prefix("__Host-noite_session=")
            .expect("session cookie value");
        let assertion_ms = 1_700_000_123_456_i64;
        sqlx::query("UPDATE auth_session SET auth_time = ? WHERE token_digest = ?")
            .bind(assertion_ms)
            .bind(crate::authority::bearer_digest(session_token))
            .execute(&h.state.pool)
            .await
            .expect("set session auth_time");
        let client_id = oauth::FIRST_PARTY_CLIENT_ID;
        let redirect = "https://app.noite.now/oauth/callback";
        let challenge = challenge_for(VERIFIER);
        let authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(client_id),
            enc(redirect),
            enc("project:read offline_access"),
            enc("at1"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, _, _) = req(&h, "GET", &authz, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        let (status, headers, _) = req(
            &h,
            "POST",
            "/oauth/consent",
            Some(&cookie),
            Some(&form_body(&[
                ("client_id", client_id),
                ("redirect_uri", redirect),
                ("scope", "project:read"),
                ("scope", "offline_access"),
                ("state", "at1"),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("resource", "noite:instance"),
                ("decision", "allow"),
            ])),
            ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        let code = query_param(&location(&headers), "code").expect("code");
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", redirect),
                ("client_id", client_id),
                ("code_verifier", VERIFIER),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let first: serde_json::Value = serde_json::from_slice(&body).expect("token json");
        assert_eq!(first["auth_time"], serde_json::json!(1_700_000_123_i64));
        let refresh = first["refresh_token"]
            .as_str()
            .expect("refresh token")
            .to_string();
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", &refresh),
                ("client_id", client_id),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let refreshed: serde_json::Value = serde_json::from_slice(&body).expect("refresh json");
        assert_eq!(
            refreshed["auth_time"],
            serde_json::json!(1_700_000_123_i64),
            "refresh preserves the original assertion time"
        );
        h.finish().await;
    }

    #[test]
    fn scope_param_splits_offline_and_refuses_unknown() {
        let (scopes, offline) = parse_scope_param("project:read offline_access").expect("parse");
        assert_eq!(scopes, vec![Scope::ProjectRead]);
        assert!(offline);
        assert!(parse_scope_param("project:read bogus:scope").is_none());
        assert!(parse_scope_param("").is_none());
        assert!(parse_scope_param("   ").is_none());
    }

    #[test]
    fn resource_param_accepts_noite_uris_only() {
        assert!(parse_resource_param(None).is_none());
        assert_eq!(
            parse_resource_param(Some("noite:instance")),
            Some(Resource::Instance)
        );
        assert_eq!(
            parse_resource_param(Some("noite:project:p1")),
            Some(Resource::Project {
                project_id: "p1".to_string()
            })
        );
        assert_eq!(
            parse_resource_param(Some("noite:target:p1:t2")),
            Some(Resource::Target {
                project_id: "p1".to_string(),
                target_id: "t2".to_string()
            })
        );
        for bad in [
            "https://api.example/x",
            "noite:",
            "noite:project:",
            "noite:target:p1",
            "noite:target:p1:t2:extra",
            "instance",
        ] {
            assert!(parse_resource_param(Some(bad)).is_none(), "{bad}");
        }
    }

    #[tokio::test]
    async fn metadata_endpoints_advertise_one_issuer() {
        let h = Harness::new().await;
        let (status, _, body) = req(
            &h,
            "GET",
            "/.well-known/oauth-authorization-server",
            None,
            None,
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let meta: serde_json::Value = serde_json::from_slice(&body).expect("json");
        let issuer = meta["issuer"].as_str().expect("issuer").to_string();
        assert!(issuer.starts_with("http://api.localhost"));
        assert_eq!(
            meta["code_challenge_methods_supported"],
            serde_json::json!(["S256"])
        );
        assert!(meta["scopes_supported"]
            .as_array()
            .expect("array")
            .iter()
            .any(|s| s == "offline_access"));
        let (status, _, body) = req(
            &h,
            "GET",
            "/.well-known/oauth-protected-resource",
            None,
            None,
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let protected: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(protected["resource"].as_str(), Some(issuer.as_str()));
    }

    #[tokio::test]
    async fn dcr_registers_and_rejects_unusable_redirects() {
        let h = Harness::new().await;
        let body = serde_json::json!({
            "redirect_uris": ["https://client.example/callback"],
            "client_name": "Test client",
        })
        .to_string();
        let builder = axum::http::Request::builder()
            .method("POST")
            .uri("/oauth/register")
            .header(header::CONTENT_TYPE, "application/json");
        let res = h
            .router
            .clone()
            .oneshot(builder.body(axum::body::Body::from(body)).expect("req"))
            .await
            .expect("res");
        assert_eq!(res.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .expect("body");
        let created: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        let client_id = created["client_id"]
            .as_str()
            .expect("client_id")
            .to_string();
        assert!(client_id.starts_with("nc_"));
        assert_eq!(created["token_endpoint_auth_method"].as_str(), Some("none"));
        // javascript: and custom schemes are unusable redirect targets.
        for bad in [
            "javascript:alert(1)",
            "myapp:/callback",
            "https://client.example:8443/callback",
        ] {
            let body = serde_json::json!({ "redirect_uris": [bad] }).to_string();
            let builder = axum::http::Request::builder()
                .method("POST")
                .uri("/oauth/register")
                .header(header::CONTENT_TYPE, "application/json");
            let res = h
                .router
                .clone()
                .oneshot(builder.body(axum::body::Body::from(body)).expect("req"))
                .await
                .expect("res");
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{bad}");
        }
        let _ = client_id;
    }

    /// First-party happy path: authorize renders the consent page on first
    /// contact (no stored consent yet), allow mints a code, the token
    /// exchange yields an access bearer with no refresh, and `prompt=none`
    /// then goes silent on the stored consent.
    #[tokio::test]
    async fn first_party_authorize_consent_code_flow() {
        let h = Harness::new().await;
        let (_principal, cookie) = seed_admin(&h).await;
        let challenge = challenge_for(VERIFIER);
        let client_id = oauth::FIRST_PARTY_CLIENT_ID;
        let redirect = "https://app.noite.now/oauth/callback";
        let authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(client_id),
            enc(redirect),
            enc("project:read"),
            enc("s1"),
            enc(&challenge),
            enc("noite:instance"),
        );
        // No stored consent yet: the page renders (first-party auto-issue
        // only kicks in once consent covers the request).
        let (status, _, body) = req(&h, "GET", &authz, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        let page = String::from_utf8(body).expect("utf8");
        assert!(page.contains("project:read"), "{page}");
        // Narrow nothing: approve everything, including no offline_access.
        let (status, headers, _) = req(
            &h,
            "POST",
            "/oauth/consent",
            Some(&cookie),
            Some(&form_body(&[
                ("client_id", client_id),
                ("redirect_uri", redirect),
                ("scope", "project:read"),
                ("state", "s1"),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("resource", "noite:instance"),
                ("decision", "allow"),
            ])),
            ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        let loc = location(&headers);
        assert!(loc.starts_with(redirect), "{loc}");
        let code = query_param(&loc, "code").expect("code");
        assert_eq!(query_param(&loc, "state").as_deref(), Some("s1"));
        // Exchange the code for an access bearer (no refresh: first-party).
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", redirect),
                ("client_id", client_id),
                ("code_verifier", VERIFIER),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let tokens: serde_json::Value = serde_json::from_slice(&body).expect("json");
        let access = tokens["access_token"].as_str().expect("access").to_string();
        assert!(access.starts_with("nt_"));
        assert!(tokens.get("refresh_token").is_none());
        assert_eq!(tokens["scope"].as_str(), Some("project:read"));
        // The bearer authorizes a real API call.
        let access_check = crate::authority::authenticate(&h.state.pool, &access).await;
        assert!(access_check.expect("db").is_some());
        // Replay burns: the same code is gone.
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", redirect),
                ("client_id", client_id),
                ("code_verifier", VERIFIER),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(String::from_utf8_lossy(&body).contains("invalid_grant"));
        // prompt=none is now silent: consent covers the request.
        let silent = format!("{authz}&prompt=none");
        let (status, headers, _) = req(&h, "GET", &silent, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::FOUND);
        assert!(location(&headers).contains("code="));
    }

    /// The first-party console and loopback dev client may request
    /// `offline_access`: the token endpoint issues a rotating refresh
    /// family, rotation hands over, and replaying a rotated-out token
    /// burns the family.
    #[tokio::test]
    async fn first_party_offline_refresh_rotation_and_reuse_kill() {
        for (client_id, redirect) in [
            (
                oauth::FIRST_PARTY_CLIENT_ID,
                "https://app.noite.now/oauth/callback",
            ),
            (oauth::DEV_CLIENT_ID, "http://localhost:5173/oauth/callback"),
        ] {
            let h = Harness::new().await;
            let (_principal, cookie) = seed_admin(&h).await;
            let challenge = challenge_for(VERIFIER);
            let authz = format!(
                "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
                enc(client_id),
                enc(redirect),
                enc("project:read offline_access"),
                enc("fp1"),
                enc(&challenge),
                enc("noite:instance"),
            );
            let (status, _, body) = req(&h, "GET", &authz, Some(&cookie), None, DASH_ORIGIN).await;
            assert_eq!(status, StatusCode::OK, "{client_id}");
            let page = String::from_utf8_lossy(&body).into_owned();
            assert!(page.contains("offline_access"), "{client_id}: {page}");
            assert_eq!(
                page.contains("value=\"offline_access\" checked"),
                client_id == oauth::FIRST_PARTY_CLIENT_ID,
                "{client_id}: {page}"
            );
            if client_id == oauth::FIRST_PARTY_CLIENT_ID {
                assert!(page.contains("Noite Console"), "{page}");
            }
            let (status, headers, _) = req(
                &h,
                "POST",
                "/oauth/consent",
                Some(&cookie),
                Some(&form_body(&[
                    ("client_id", client_id),
                    ("redirect_uri", redirect),
                    ("scope", "project:read"),
                    ("scope", "offline_access"),
                    ("state", "fp1"),
                    ("code_challenge", &challenge),
                    ("code_challenge_method", "S256"),
                    ("resource", "noite:instance"),
                    ("decision", "allow"),
                ])),
                ORIGIN,
            )
            .await;
            assert_eq!(status, StatusCode::FOUND, "{client_id}");
            let code = query_param(&location(&headers), "code").expect("code");
            let (status, _, body) = req(
                &h,
                "POST",
                "/oauth/token",
                None,
                Some(&form_body(&[
                    ("grant_type", "authorization_code"),
                    ("code", &code),
                    ("redirect_uri", redirect),
                    ("client_id", client_id),
                    ("code_verifier", VERIFIER),
                ])),
                DASH_ORIGIN,
            )
            .await;
            assert_eq!(
                status,
                StatusCode::OK,
                "{client_id}: {}",
                String::from_utf8_lossy(&body)
            );
            let first: serde_json::Value = serde_json::from_slice(&body).expect("json");
            assert_eq!(first["scope"].as_str(), Some("project:read"));
            let issue_scopes: String = sqlx::query_scalar(
                "SELECT scopes FROM audit_log WHERE action = 'oauth.issue' ORDER BY id DESC LIMIT 1",
            )
            .fetch_one(&h.state.pool)
            .await
            .expect("oauth.issue audit");
            assert!(
                issue_scopes.contains("\"offline_access\""),
                "{client_id}: {issue_scopes}"
            );
            let refresh = first["refresh_token"]
                .as_str()
                .expect("refresh")
                .to_string();
            assert!(refresh.starts_with("rt_"));
            // Rotate once: a fresh refresh token and access bearer.
            let (status, _, body) = req(
                &h,
                "POST",
                "/oauth/token",
                None,
                Some(&form_body(&[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &refresh),
                    ("client_id", client_id),
                ])),
                DASH_ORIGIN,
            )
            .await;
            assert_eq!(
                status,
                StatusCode::OK,
                "{client_id}: {}",
                String::from_utf8_lossy(&body)
            );
            let second: serde_json::Value = serde_json::from_slice(&body).expect("json");
            let next = second["refresh_token"]
                .as_str()
                .expect("refresh")
                .to_string();
            assert_ne!(next, refresh);
            assert_eq!(second["scope"].as_str(), Some("project:read"));
            // Replay the rotated-out token: refused, and the whole family
            // burns so the latest successor refuses too.
            for token in [&refresh, &next] {
                let (status, _, body) = req(
                    &h,
                    "POST",
                    "/oauth/token",
                    None,
                    Some(&form_body(&[
                        ("grant_type", "refresh_token"),
                        ("refresh_token", token),
                        ("client_id", client_id),
                    ])),
                    DASH_ORIGIN,
                )
                .await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{client_id}");
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&body).expect("json")["error"],
                    serde_json::json!("invalid_grant")
                );
            }
            let kill_actor: String = sqlx::query_scalar(
                "SELECT actor_id FROM audit_log WHERE action = 'oauth.reuse_kill' ORDER BY id DESC LIMIT 1",
            )
            .fetch_one(&h.state.pool)
            .await
            .expect("oauth.reuse_kill audit");
            assert_eq!(kill_actor, client_id);
        }
    }

    /// Consent without offline approval does not cover a later silent
    /// offline request: `prompt=none` returns `consent_required` instead of
    /// minting a refresh-bearing code.
    #[tokio::test]
    async fn silent_offline_requires_stored_consent() {
        let h = Harness::new().await;
        let (_principal, cookie) = seed_admin(&h).await;
        let challenge = challenge_for(VERIFIER);
        let redirect = "https://app.noite.now/oauth/callback";
        let authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(oauth::FIRST_PARTY_CLIENT_ID),
            enc(redirect),
            enc("project:read offline_access"),
            enc("f1"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, _, body) = req(&h, "GET", &authz, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        assert!(String::from_utf8_lossy(&body).contains("value=\"offline_access\" checked"));
        // The user unchecks offline_access and allows only project:read.
        let (status, headers, _) = req(
            &h,
            "POST",
            "/oauth/consent",
            Some(&cookie),
            Some(&form_body(&[
                ("client_id", oauth::FIRST_PARTY_CLIENT_ID),
                ("redirect_uri", redirect),
                ("scope", "project:read"),
                ("state", "f1"),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("resource", "noite:instance"),
                ("decision", "allow"),
            ])),
            ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        let code = query_param(&location(&headers), "code").expect("code");
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", redirect),
                ("client_id", oauth::FIRST_PARTY_CLIENT_ID),
                ("code_verifier", VERIFIER),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let tokens: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert!(tokens.get("refresh_token").is_none());
        // Silent offline request: not covered, no code, no refresh token.
        let silent = format!("{authz}&prompt=none");
        let (status, headers, _) = req(&h, "GET", &silent, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::FOUND);
        let loc = location(&headers);
        assert_eq!(
            query_param(&loc, "error").as_deref(),
            Some("consent_required"),
            "{loc}"
        );
        assert!(query_param(&loc, "code").is_none(), "{loc}");
        // Interactive repeat shows the consent page again (user still sees
        // the offline choice); it never auto-mints.
        let (status, _, body) = req(&h, "GET", &authz, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        assert!(String::from_utf8_lossy(&body).contains("value=\"offline_access\" checked"));
        // A silent non-offline request is still covered by the consent row.
        let plain = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}&prompt=none",
            enc(oauth::FIRST_PARTY_CLIENT_ID),
            enc(redirect),
            enc("project:read"),
            enc("f1b"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, headers, _) = req(&h, "GET", &plain, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::FOUND);
        assert!(query_param(&location(&headers), "code").is_some());
    }

    /// Revoking the entitlement behind a refresh family kills the family
    /// and refuses the next rotation.
    #[tokio::test]
    async fn revoking_entitlement_kills_refresh_family() {
        let h = Harness::new().await;
        let (principal, cookie, entitlement_id) = seed_reader(&h).await;
        let refresh = first_party_offline_refresh_token(&h, &cookie, "rev1").await;
        let mut conn = h.state.pool.acquire().await.expect("conn");
        let resolution = crate::authority::revoke_grant_match(&mut conn, &entitlement_id)
            .await
            .expect("revoke entitlement");
        assert_eq!(
            resolution,
            crate::authority::RevokeResolution::Revoked(entitlement_id.clone())
        );
        conn.close().await.expect("close");
        let revoked: Option<String> = sqlx::query_scalar(
            "SELECT revoked_at FROM oauth_refresh_family WHERE principal_id = ? ORDER BY created_at DESC LIMIT 1",
        )
        .bind(&principal)
        .fetch_one(&h.state.pool)
        .await
        .expect("family");
        assert!(
            revoked.is_some(),
            "entitlement revoke kills refresh families"
        );
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", &refresh),
                ("client_id", oauth::FIRST_PARTY_CLIENT_ID),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).expect("json")["error"],
            serde_json::json!("invalid_grant")
        );
    }

    /// Disabling the principal kills its refresh families too; the token
    /// can never rotate after the principal is disabled.
    #[tokio::test]
    async fn disabling_principal_kills_refresh_family() {
        let h = Harness::new().await;
        let (principal, cookie) = seed_admin(&h).await;
        let refresh = first_party_offline_refresh_token(&h, &cookie, "dis1").await;
        let mut conn = h.state.pool.acquire().await.expect("conn");
        assert!(
            crate::authority::disable_principal(&mut conn, "test", &principal)
                .await
                .expect("disable")
        );
        conn.close().await.expect("close");
        let revoked: Option<String> = sqlx::query_scalar(
            "SELECT revoked_at FROM oauth_refresh_family WHERE principal_id = ? ORDER BY created_at DESC LIMIT 1",
        )
        .bind(&principal)
        .fetch_one(&h.state.pool)
        .await
        .expect("family");
        assert!(
            revoked.is_some(),
            "disabling a principal kills refresh families"
        );
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", &refresh),
                ("client_id", oauth::FIRST_PARTY_CLIENT_ID),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).expect("json")["error"],
            serde_json::json!("invalid_grant")
        );
    }

    /// A short-lived bearer cannot justify minting a refresh family: the
    /// code exchange requires standing holdings when offline is approved.
    #[tokio::test]
    async fn temporary_bearer_does_not_justify_refresh_family() {
        let h = Harness::new().await;
        let (principal, cookie) = seed_bare(&h).await;
        let expires_at = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        crate::authority::create_grant(
            &h.state.pool,
            &NewGrant {
                principal_id: principal.clone(),
                label: "temp".to_string(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Instance,
                expires_at: Some(expires_at),
            },
        )
        .await
        .expect("temporary grant");
        let challenge = challenge_for(VERIFIER);
        let redirect = "https://app.noite.now/oauth/callback";
        let authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(oauth::FIRST_PARTY_CLIENT_ID),
            enc(redirect),
            enc("project:read offline_access"),
            enc("temp1"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, _, _) = req(&h, "GET", &authz, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        let (status, headers, _) = req(
            &h,
            "POST",
            "/oauth/consent",
            Some(&cookie),
            Some(&form_body(&[
                ("client_id", oauth::FIRST_PARTY_CLIENT_ID),
                ("redirect_uri", redirect),
                ("scope", "project:read"),
                ("scope", "offline_access"),
                ("state", "temp1"),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("resource", "noite:instance"),
                ("decision", "allow"),
            ])),
            ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        let code = query_param(&location(&headers), "code").expect("code");
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", redirect),
                ("client_id", oauth::FIRST_PARTY_CLIENT_ID),
                ("code_verifier", VERIFIER),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).expect("json")["error"],
            serde_json::json!("invalid_grant")
        );
        let families: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM oauth_refresh_family WHERE principal_id = ?")
                .bind(&principal)
                .fetch_one(&h.state.pool)
                .await
                .expect("count");
        assert_eq!(families, 0);
    }

    /// The dev client pins `/oauth/callback` and may refresh only when the
    /// runner's public origin is loopback; the first-party console keeps
    /// its refresh capability on a public origin.
    #[tokio::test]
    async fn dev_client_refresh_gated_to_loopback_and_callback_path() {
        let h = Harness::new().await;
        let (_principal, cookie) = seed_admin(&h).await;
        let challenge = challenge_for(VERIFIER);
        let bad = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(oauth::DEV_CLIENT_ID),
            enc("http://localhost:5173/not-callback"),
            enc("project:read offline_access"),
            enc("devb"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, _, _) = req(&h, "GET", &bad, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let good = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(oauth::DEV_CLIENT_ID),
            enc("http://127.0.0.1:4000/oauth/callback"),
            enc("project:read offline_access"),
            enc("devg"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, _, body) = req(&h, "GET", &good, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        let page = String::from_utf8_lossy(&body);
        assert!(page.contains("offline_access"), "{page}");
        assert!(!page.contains("value=\"offline_access\" checked"), "{page}");

        let prod = Harness::with_config(|c| c.base_domain = "example.com".to_string()).await;
        let (_prod_principal, prod_cookie) = seed_admin(&prod).await;
        let dev_authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(oauth::DEV_CLIENT_ID),
            enc("http://localhost:5173/oauth/callback"),
            enc("project:read offline_access"),
            enc("devp"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, headers, _) = req(
            &prod,
            "GET",
            &dev_authz,
            Some(&prod_cookie),
            None,
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        assert_eq!(
            query_param(&location(&headers), "error").as_deref(),
            Some("invalid_scope")
        );
        let fp_authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(oauth::FIRST_PARTY_CLIENT_ID),
            enc("https://app.noite.now/oauth/callback"),
            enc("project:read offline_access"),
            enc("fpp"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, _, body) = req(
            &prod,
            "GET",
            &fp_authz,
            Some(&prod_cookie),
            None,
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(String::from_utf8_lossy(&body).contains("value=\"offline_access\" checked"));
    }

    /// First-party and dev requests wider than the principal's grants are
    /// narrowed to the held intersection, shown on the consent page and
    /// token response, and still silent-reapprovable; an empty intersection
    /// refuses, and a CIMD client requesting beyond its grants still gets
    /// `invalid_scope`.
    #[tokio::test]
    async fn first_party_broad_scope_narrows_but_cimd_refuses() {
        let h = Harness::new().await;
        let (_principal, cookie, _entitlement) = seed_reader(&h).await;
        let challenge = challenge_for(VERIFIER);
        let redirect = "https://app.noite.now/oauth/callback";
        let authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(oauth::FIRST_PARTY_CLIENT_ID),
            enc(redirect),
            enc("project:read project:deploy"),
            enc("narrow1"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, _, body) = req(&h, "GET", &authz, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        let page = String::from_utf8(body).expect("utf8");
        assert!(page.contains("project:read"), "{page}");
        assert!(!page.contains("project:deploy"), "{page}");
        // Approve the narrowed checkbox set.
        let (status, headers, _) = req(
            &h,
            "POST",
            "/oauth/consent",
            Some(&cookie),
            Some(&form_body(&[
                ("client_id", oauth::FIRST_PARTY_CLIENT_ID),
                ("redirect_uri", redirect),
                ("scope", "project:read"),
                ("state", "narrow1"),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("resource", "noite:instance"),
                ("decision", "allow"),
            ])),
            ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        let code = query_param(&location(&headers), "code").expect("code");
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", redirect),
                ("client_id", oauth::FIRST_PARTY_CLIENT_ID),
                ("code_verifier", VERIFIER),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let tokens: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(tokens["scope"].as_str(), Some("project:read"));
        // Silent re-approval of the same broad request keeps working with
        // the narrowed set.
        let silent = format!("{authz}&prompt=none");
        let (status, headers, _) = req(&h, "GET", &silent, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::FOUND);
        let silent_code = query_param(&location(&headers), "code").expect("silent code");
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "authorization_code"),
                ("code", &silent_code),
                ("redirect_uri", redirect),
                ("client_id", oauth::FIRST_PARTY_CLIENT_ID),
                ("code_verifier", VERIFIER),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let silent_tokens: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(silent_tokens["scope"].as_str(), Some("project:read"));
        // Empty intersection: only an unheld scope was requested.
        let empty = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(oauth::FIRST_PARTY_CLIENT_ID),
            enc(redirect),
            enc("project:deploy"),
            enc("empty1"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, headers, _) = req(&h, "GET", &empty, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::FOUND);
        assert_eq!(
            query_param(&location(&headers), "error").as_deref(),
            Some("invalid_scope")
        );
        // CIMD client: broader than held is still refused outright.
        let cimd_url = "https://third.example/oauth/client.json";
        let cimd_redirect = "https://third.example/callback";
        let doc = serde_json::json!({
            "redirect_uris": [cimd_redirect],
            "client_name": "Third party",
        });
        oauth::cimd_store(&h.state.pool, cimd_url, Some(&doc))
            .await
            .expect("cimd cache");
        let cimd_authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(cimd_url),
            enc(cimd_redirect),
            enc("project:read project:deploy"),
            enc("cimd1"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, headers, _) =
            req(&h, "GET", &cimd_authz, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::FOUND);
        let loc = location(&headers);
        assert_eq!(query_param(&loc, "error").as_deref(), Some("invalid_scope"));
        assert_eq!(query_param(&loc, "state").as_deref(), Some("cimd1"));
        assert!(query_param(&loc, "code").is_none());
    }

    /// The cloud platform keeps the human OAuth surface open: the
    /// first-party console discovers metadata, authorizes, and refreshes.
    #[tokio::test]
    async fn cloud_tenancy_allows_console_oauth() {
        let h = Harness::with_config(|c| c.tenancy = crate::config::Tenancy::Cloud).await;
        let (_principal, cookie) = seed_admin(&h).await;
        let refresh = first_party_offline_refresh_token(&h, &cookie, "cloud1").await;
        assert!(!refresh.is_empty());
        h.finish().await;
    }

    /// Wrong verifier, wrong client, unknown code: every failure is
    /// `invalid_grant` with no oracle between them.
    #[tokio::test]
    async fn code_exchange_failures_are_indistinguishable() {
        let h = Harness::new().await;
        let (_principal, cookie) = seed_admin(&h).await;
        let challenge = challenge_for(VERIFIER);
        let client_id = oauth::FIRST_PARTY_CLIENT_ID;
        let redirect = "https://app.noite.now/oauth/callback";
        async fn mint_code(h: &Harness, cookie: &str, challenge: &str, state: &str) -> String {
            let client_id = oauth::FIRST_PARTY_CLIENT_ID;
            let redirect = "https://app.noite.now/oauth/callback";
            let authz = format!(
                "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256",
                enc(client_id),
                enc(redirect),
                enc("project:read"),
                enc(state),
                enc(challenge),
            );
            let (status, headers, _) = req(h, "GET", &authz, Some(cookie), None, DASH_ORIGIN).await;
            if status == StatusCode::FOUND {
                return query_param(&location(&headers), "code").expect("code");
            }
            assert_eq!(status, StatusCode::OK);
            let (status, headers, _) = req(
                h,
                "POST",
                "/oauth/consent",
                Some(cookie),
                Some(&form_body(&[
                    ("client_id", client_id),
                    ("redirect_uri", redirect),
                    ("scope", "project:read"),
                    ("state", state),
                    ("code_challenge", challenge),
                    ("code_challenge_method", "S256"),
                    ("resource", "noite:instance"),
                    ("decision", "allow"),
                ])),
                ORIGIN,
            )
            .await;
            assert_eq!(status, StatusCode::FOUND);
            let loc_dbg = location(&headers);
            eprintln!("LOC: {loc_dbg}");
            query_param(&loc_dbg, "code").expect("code")
        }
        // Unknown code.
        let (status, _, _) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "authorization_code"),
                ("code", "oc_doesnotexist000000000000000000000001"),
                ("redirect_uri", redirect),
                ("client_id", client_id),
                ("code_verifier", VERIFIER),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // Wrong verifier (fresh code stays single-use afterwards).
        let code = mint_code(&h, &cookie, &challenge, "s2").await;
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", redirect),
                ("client_id", client_id),
                (
                    "code_verifier",
                    "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                ),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{}",
            String::from_utf8_lossy(&body)
        );
        // Wrong client id.
        let (status, _, _) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", redirect),
                ("client_id", "https://evil.example"),
                ("code_verifier", VERIFIER),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// Third-party flow with `offline_access`: the token endpoint owes a
    /// refresh family, rotation hands over, and replaying a rotated token
    /// burns the family (the successor refuses too).
    #[tokio::test]
    async fn third_party_offline_rotation_and_reuse_kill() {
        let h = Harness::new().await;
        let (_principal, cookie) = seed_admin(&h).await;
        // Register a public client first.
        let body = serde_json::json!({
            "redirect_uris": ["https://client.example/callback"],
            "client_name": "Third",
        })
        .to_string();
        let builder = axum::http::Request::builder()
            .method("POST")
            .uri("/oauth/register")
            .header(header::CONTENT_TYPE, "application/json");
        let res = h
            .router
            .clone()
            .oneshot(builder.body(axum::body::Body::from(body)).expect("req"))
            .await
            .expect("res");
        assert_eq!(res.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .expect("body");
        let created: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        let client_id = created["client_id"].as_str().expect("id").to_string();
        let redirect = "https://client.example/callback";
        let challenge = challenge_for(VERIFIER);
        let authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(&client_id),
            enc(redirect),
            enc("project:read offline_access"),
            enc("s3"),
            enc(&challenge),
            enc("noite:instance"),
        );
        // Third-party: always the consent page, even with coverage later.
        let (status, _, _) = req(&h, "GET", &authz, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        let (status, headers, _) = req(
            &h,
            "POST",
            "/oauth/consent",
            Some(&cookie),
            Some(&form_body(&[
                ("client_id", &client_id),
                ("redirect_uri", redirect),
                ("scope", "project:read"),
                ("scope", "offline_access"),
                ("state", "s3"),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("resource", "noite:instance"),
                ("decision", "allow"),
            ])),
            ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        let code = query_param(&location(&headers), "code").expect("code");
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", redirect),
                ("client_id", &client_id),
                ("code_verifier", VERIFIER),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let first: serde_json::Value = serde_json::from_slice(&body).expect("json");
        let refresh = first["refresh_token"]
            .as_str()
            .expect("refresh")
            .to_string();
        assert!(refresh.starts_with("rt_"));
        // Rotate once.
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", &refresh),
                ("client_id", &client_id),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let second: serde_json::Value = serde_json::from_slice(&body).expect("json");
        let refresh2 = second["refresh_token"]
            .as_str()
            .expect("refresh2")
            .to_string();
        assert_ne!(refresh, refresh2);
        // Replay the rotated token: invalid_grant, and the family burns —
        // even the latest successor refuses.
        let (status, _, _) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", &refresh),
                ("client_id", &client_id),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", &refresh2),
                ("client_id", &client_id),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{}",
            String::from_utf8_lossy(&body)
        );
        // Revoke the access bearer: it authorizes nothing afterwards.
        let access = second["access_token"].as_str().expect("access").to_string();
        let (status, _, _) = req(
            &h,
            "POST",
            "/oauth/revoke",
            None,
            Some(&form_body(&[("token", &access)])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let gone = crate::authority::authenticate(&h.state.pool, &access)
            .await
            .expect("db");
        assert!(gone.is_none());
        // Revoking the unknown is still 200.
        let (status, _, _) = req(
            &h,
            "POST",
            "/oauth/revoke",
            None,
            Some(&form_body(&[(
                "token",
                "nt_unknown00000000000000000000001",
            )])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    /// The fetch surface rides the dashboard-origins CORS posture: an
    /// allowed dashboard origin gets the echo, any other browser origin is
    /// refused before the handler runs, and non-browser clients (no
    /// `Origin`) pass through untouched.
    #[tokio::test]
    async fn dashboard_cors_posture() {
        use tower::ServiceExt as _;
        let h = Harness::new().await;
        async fn get(h: &Harness, origin: Option<&str>) -> axum::response::Response {
            let mut builder = axum::http::Request::builder()
                .method("GET")
                .uri("/.well-known/oauth-authorization-server");
            if let Some(o) = origin {
                builder = builder.header(header::ORIGIN, o);
            }
            h.router
                .clone()
                .oneshot(builder.body(axum::body::Body::empty()).expect("req"))
                .await
                .expect("res")
        }
        // Allowed dashboard origin: metadata answers with the echo.
        let res = get(&h, Some("https://app.noite.now")).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&axum::http::HeaderValue::from_static(
                "https://app.noite.now"
            ))
        );
        // Foreign browser origin: refused, with no echo.
        let res = get(&h, Some("https://evil.example")).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert!(res
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none());
        let body = axum::body::to_bytes(res.into_body(), 1 << 16)
            .await
            .expect("body");
        assert!(String::from_utf8_lossy(&body).contains("origin_not_allowed"));
        // No Origin at all (curl, CLIs, server-side): untouched.
        let res = get(&h, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none());
        // The token endpoint enforces the same gate before parsing.
        let builder = axum::http::Request::builder()
            .method("POST")
            .uri("/oauth/token")
            .header(header::ORIGIN, "https://evil.example")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        let res = h
            .router
            .clone()
            .oneshot(
                builder
                    .body(axum::body::Body::from("grant_type=refresh_token"))
                    .expect("req"),
            )
            .await
            .expect("res");
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    /// No session: `prompt=none` returns `login_required` to the client
    /// (stack spec §4.4), an interactive request bounces to the login page
    /// with `?next=`, and a consent POST is refused outright — never a
    /// bare 401 on a top-level navigation.
    #[tokio::test]
    async fn no_session_recovers_through_redirects() {
        let h = Harness::new().await;
        let challenge = challenge_for(VERIFIER);
        let client_id = oauth::FIRST_PARTY_CLIENT_ID;
        let redirect = "https://app.noite.now/oauth/callback";
        let base = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(client_id),
            enc(redirect),
            enc("project:read"),
            enc("s9"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, headers, _) = req(
            &h,
            "GET",
            &format!("{base}&prompt=none"),
            None,
            None,
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        let loc = location(&headers);
        assert!(loc.contains("error=login_required"), "{loc}");
        assert!(loc.starts_with(redirect), "{loc}");
        let (status, headers, _) = req(&h, "GET", &base, None, None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::FOUND);
        let loc = location(&headers);
        assert!(
            loc.starts_with("http://id.localhost:9080/operator/authorize?"),
            "{loc}"
        );
        assert!(loc.contains("return_to="), "{loc}");
        assert!(loc.contains("state=eyJ2Ijoy"), "{loc}");
        let (status, _, _) = req(
            &h,
            "POST",
            "/oauth/consent",
            None,
            Some(&form_body(&[
                ("client_id", client_id),
                ("redirect_uri", redirect),
                ("scope", "project:read"),
                ("decision", "allow"),
            ])),
            ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// An OAuth-minted bearer authorizes the MCP endpoint, and the MCP
    /// 401 carries the protected-resource discovery challenge: a DCR
    /// client on a loopback redirect goes authorize → consent → token →
    /// tools/list end to end.
    #[tokio::test]
    async fn oauth_bearer_authorizes_mcp_with_discovery_challenge() {
        use tower::ServiceExt as _;
        let h = Harness::new().await;
        let (_principal, cookie) = seed_admin(&h).await;
        let body = serde_json::json!({
            "redirect_uris": ["http://localhost:5173/callback"],
            "client_name": "MCP host",
        })
        .to_string();
        let builder = axum::http::Request::builder()
            .method("POST")
            .uri("/oauth/register")
            .header(header::CONTENT_TYPE, "application/json");
        let res = h
            .router
            .clone()
            .oneshot(builder.body(axum::body::Body::from(body)).expect("req"))
            .await
            .expect("res");
        assert_eq!(res.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .expect("body");
        let created: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        let client_id = created["client_id"].as_str().expect("id").to_string();
        let redirect = "http://localhost:5173/callback";
        let challenge = challenge_for(VERIFIER);
        let authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(&client_id),
            enc(redirect),
            enc("project:read"),
            enc("mcp1"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, _, _) = req(&h, "GET", &authz, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        let (status, headers, _) = req(
            &h,
            "POST",
            "/oauth/consent",
            Some(&cookie),
            Some(&form_body(&[
                ("client_id", &client_id),
                ("redirect_uri", redirect),
                ("scope", "project:read"),
                ("state", "mcp1"),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("resource", "noite:instance"),
                ("decision", "allow"),
            ])),
            ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        let code = query_param(&location(&headers), "code").expect("code");
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", redirect),
                ("client_id", &client_id),
                ("code_verifier", VERIFIER),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let tokens: serde_json::Value = serde_json::from_slice(&body).expect("json");
        let access = tokens["access_token"].as_str().expect("access").to_string();
        // tools/list with the OAuth bearer: authorized, not a 401/403.
        let rpc = axum::http::Request::post("/api/v1/mcp")
            .header(header::AUTHORIZATION, format!("Bearer {access}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(
                serde_json::json!({
                    "jsonrpc": "2.0", "id": 7, "method": "tools/list", "params": {}
                })
                .to_string(),
            ))
            .expect("rpc");
        let res = h.router.clone().oneshot(rpc).await.expect("mcp");
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .expect("body");
        let listed: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert!(listed.get("result").is_some(), "{listed}");
        // Without the bearer the same endpoint advertises discovery.
        let anon = axum::http::Request::post("/api/v1/mcp")
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from("{}"))
            .expect("rpc");
        let res = h.router.clone().oneshot(anon).await.expect("mcp");
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        let challenge = res
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .expect("challenge")
            .to_str()
            .expect("ascii");
        assert!(challenge.contains("resource_metadata="), "{challenge}");
    }

    /// Unchecking a consent box (or leaving `offline_access` off) keeps
    /// it out of the code: the page carries no hidden scope copy, so the
    /// minted token holds exactly the checked boxes.
    #[tokio::test]
    async fn consent_narrowing_drops_unchecked_scopes() {
        let h = Harness::new().await;
        let (_principal, cookie) = seed_admin(&h).await;
        let body = serde_json::json!({
            "redirect_uris": ["http://localhost:9/cb"],
            "client_name": "Narrow",
        })
        .to_string();
        let builder = axum::http::Request::builder()
            .method("POST")
            .uri("/oauth/register")
            .header(header::CONTENT_TYPE, "application/json");
        let res = h
            .router
            .clone()
            .oneshot(builder.body(axum::body::Body::from(body)).expect("req"))
            .await
            .expect("res");
        assert_eq!(res.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .expect("body");
        let created: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        let client_id = created["client_id"].as_str().expect("id").to_string();
        let redirect = "http://localhost:9/cb";
        let challenge = challenge_for(VERIFIER);
        let authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(&client_id),
            enc(redirect),
            enc("project:read project:deploy offline_access"),
            enc("n1"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, _, _) = req(&h, "GET", &authz, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        // Approve only project:read: deploy unchecked, offline left off.
        let (status, headers, _) = req(
            &h,
            "POST",
            "/oauth/consent",
            Some(&cookie),
            Some(&form_body(&[
                ("client_id", &client_id),
                ("redirect_uri", redirect),
                ("scope", "project:read"),
                ("state", "n1"),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("resource", "noite:instance"),
                ("decision", "allow"),
            ])),
            ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        let loc = location(&headers);
        assert!(loc.contains("code="), "{loc}");
        assert!(query_param(&loc, "iss").is_some(), "{loc}");
        let code = query_param(&loc, "code").expect("code");
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", redirect),
                ("client_id", &client_id),
                ("code_verifier", VERIFIER),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let tokens: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(tokens["scope"].as_str(), Some("project:read"));
        assert!(tokens.get("refresh_token").is_none());
        // Approving nothing at all is a denial, not an empty grant.
        let (status, headers, _) = req(
            &h,
            "POST",
            "/oauth/consent",
            Some(&cookie),
            Some(&form_body(&[
                ("client_id", &client_id),
                ("redirect_uri", redirect),
                ("state", "n1"),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("resource", "noite:instance"),
                ("decision", "allow"),
            ])),
            ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        assert!(location(&headers).contains("error=access_denied"));
    }

    /// Revoking a refresh token kills the family: the successor exchange
    /// fails closed with `invalid_grant`, and re-revoking stays 200.
    #[tokio::test]
    async fn revoke_refresh_kills_family() {
        let h = Harness::new().await;
        let (_principal, cookie) = seed_admin(&h).await;
        let body = serde_json::json!({
            "redirect_uris": ["http://localhost:9/cb2"],
            "client_name": "Revoker",
        })
        .to_string();
        let builder = axum::http::Request::builder()
            .method("POST")
            .uri("/oauth/register")
            .header(header::CONTENT_TYPE, "application/json");
        let res = h
            .router
            .clone()
            .oneshot(builder.body(axum::body::Body::from(body)).expect("req"))
            .await
            .expect("res");
        assert_eq!(res.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .expect("body");
        let created: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        let client_id = created["client_id"].as_str().expect("id").to_string();
        let redirect = "http://localhost:9/cb2";
        let challenge = challenge_for(VERIFIER);
        let authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}",
            enc(&client_id),
            enc(redirect),
            enc("project:read offline_access"),
            enc("r1"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, _, _) = req(&h, "GET", &authz, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        let (status, headers, _) = req(
            &h,
            "POST",
            "/oauth/consent",
            Some(&cookie),
            Some(&form_body(&[
                ("client_id", &client_id),
                ("redirect_uri", redirect),
                ("scope", "project:read"),
                ("scope", "offline_access"),
                ("state", "r1"),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("resource", "noite:instance"),
                ("decision", "allow"),
            ])),
            ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        let code = query_param(&location(&headers), "code").expect("code");
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", redirect),
                ("client_id", &client_id),
                ("code_verifier", VERIFIER),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let first: serde_json::Value = serde_json::from_slice(&body).expect("json");
        let refresh = first["refresh_token"]
            .as_str()
            .expect("refresh")
            .to_string();
        // Revoke the refresh token itself (not the access bearer).
        let (status, _, _) = req(
            &h,
            "POST",
            "/oauth/revoke",
            None,
            Some(&form_body(&[("token", &refresh)])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // The family is dead: the revoked token no longer rotates.
        let (status, _, body) = req(
            &h,
            "POST",
            "/oauth/token",
            None,
            Some(&form_body(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", &refresh),
                ("client_id", &client_id),
            ])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(
            (serde_json::from_slice::<serde_json::Value>(&body).expect("json"))["error"],
            serde_json::json!("invalid_grant")
        );
        // Re-revoking the same token stays 200 (idempotent).
        let (status, _, _) = req(
            &h,
            "POST",
            "/oauth/revoke",
            None,
            Some(&form_body(&[("token", &refresh)])),
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    /// Opaque origins stay refused: a form POST from a document that
    /// hides its referrer arrives with `Origin: null` (real Chromium
    /// behavior), and the same-origin gate must not mistake it for the
    /// API origin. The pages send `Referrer-Policy: same-origin` so real
    /// browsers carry the real `Origin` instead.
    #[tokio::test]
    async fn null_origin_consent_refused() {
        let h = Harness::new().await;
        let (_principal, cookie) = seed_admin(&h).await;
        let (status, _, _) = req(
            &h,
            "POST",
            "/oauth/consent",
            Some(&cookie),
            Some(&form_body(&[
                ("client_id", oauth::FIRST_PARTY_CLIENT_ID),
                ("redirect_uri", "https://app.noite.now/oauth/callback"),
                ("scope", "project:read"),
                ("decision", "allow"),
            ])),
            "null",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// A principal with no grants cannot authorize anything, and a bad
    /// redirect never earns a bounce.
    #[tokio::test]
    async fn ungranted_scope_and_bad_redirect_refuse() {
        let h = Harness::new().await;
        let (_principal, cookie) = seed_bare(&h).await;
        let challenge = challenge_for(VERIFIER);
        let authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&code_challenge={}&code_challenge_method=S256",
            enc(oauth::FIRST_PARTY_CLIENT_ID),
            enc("https://app.noite.now/oauth/callback"),
            enc("project:read"),
            enc(&challenge),
        );
        let (status, headers, _) = req(&h, "GET", &authz, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::FOUND);
        assert!(location(&headers).contains("error=invalid_scope"));
        // Bad redirect: plain 400, no Location to an attacker page.
        let bad = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&code_challenge={}&code_challenge_method=S256",
            enc(oauth::FIRST_PARTY_CLIENT_ID),
            enc("https://evil.example/callback"),
            enc("project:read"),
            enc(&challenge),
        );
        let (status, headers, _) = req(&h, "GET", &bad, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(headers.get(header::LOCATION).is_none());
        // prompt=none without stored consent: consent_required, not a page.
        // (A fresh admin: grantable passes, but no consent row covers it.)
        let (_admin2, admin_cookie) = seed_admin(&h).await;
        let none = format!("{authz}&prompt=none");
        let (status, headers, _) =
            req(&h, "GET", &none, Some(&admin_cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::FOUND);
        assert!(location(&headers).contains("error=consent_required"));
    }

    // ---------------------------------------------------------------------------
    // GitHub Actions OIDC exchange + trust management
    // ---------------------------------------------------------------------------

    use crate::authority::oidc::{self, testkeys as tk};

    async fn admin_bearer(h: &Harness) -> String {
        let id = new_id();
        crate::authority::create_principal(&h.state.pool, &id, "operator", "test-op")
            .await
            .expect("principal");
        let (_meta, bearer) = create_grant(
            &h.state.pool,
            &NewGrant {
                principal_id: id,
                label: "test".to_string(),
                scopes: vec![Scope::InstanceAdmin],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("grant");
        bearer
    }

    async fn limited_bearer(h: &Harness) -> String {
        let id = new_id();
        crate::authority::create_principal(&h.state.pool, &id, "operator", "limited-op")
            .await
            .expect("principal");
        let (_meta, bearer) = create_grant(
            &h.state.pool,
            &NewGrant {
                principal_id: id,
                label: "test".to_string(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Project {
                    project_id: "app".to_string(),
                },
                expires_at: None,
            },
        )
        .await
        .expect("grant");
        bearer
    }

    async fn seed_policy(h: &Harness, repository: &str) {
        let mut conn = h.state.pool.acquire().await.expect("acquire");
        let principal = oidc::ensure_ci_principal(&mut conn, repository)
            .await
            .expect("principal");
        oidc::create_policy(
            &mut conn,
            &oidc::NewTrustPolicy {
                principal_id: principal,
                label: String::new(),
                repository: repository.to_string(),
                repository_id: Some(42),
                ref_pattern: Some("refs/heads/main".to_string()),
                environment_pattern: None,
                job_workflow_ref_pattern: None,
                scopes: vec![Scope::ProjectDeploy],
                resource: Resource::Project {
                    project_id: "app".to_string(),
                },
            },
        )
        .await
        .expect("policy");
    }

    async fn bearer_req(
        h: &Harness,
        method: &str,
        uri: &str,
        bearer: Option<&str>,
        json: Option<serde_json::Value>,
    ) -> (StatusCode, Vec<u8>) {
        let mut builder = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            // The default allowlist carries the first-party dashboard
            // origin; the trust routes sit behind the origin check like
            // every `/api/v1/*` route, so tests present it.
            .header(header::ORIGIN, "https://app.noite.now");
        if let Some(b) = bearer {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {b}"));
        }
        let body = match json {
            Some(v) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                axum::body::Body::from(v.to_string())
            }
            None => axum::body::Body::empty(),
        };
        let res = h
            .router
            .clone()
            .oneshot(builder.body(body).expect("request"))
            .await
            .expect("response");
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .expect("body")
            .to_vec();
        (status, bytes)
    }

    fn exchange_body(token: &str, token_type: &str) -> String {
        form_body(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", token),
            ("subject_token_type", token_type),
        ])
    }

    fn invalid_grant(bytes: &[u8]) {
        let v: serde_json::Value = serde_json::from_slice(bytes).expect("json");
        assert_eq!(
            v.get("error").and_then(|e| e.as_str()),
            Some("invalid_grant")
        );
        assert_eq!(
            v.get("error_description").and_then(|e| e.as_str()),
            Some("token exchange failed")
        );
    }

    #[tokio::test]
    async fn exchange_mints_bounded_grant_on_match() {
        let h = Harness::new().await;
        let issuer = tk::spawn_issuer(tk::jwks_value()).await;
        seed_policy(&h, "o/r").await;
        let aud = h.state.config.public_api_origin();
        let token = tk::mint(&issuer, &aud, None, None);
        let res = oidc_exchange_with_issuer(
            h.state.clone(),
            Some(token),
            Some(oidc::ID_TOKEN_TYPE.to_string()),
            &issuer,
        )
        .await
        .into_response();
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .expect("body");
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v.get("token_type").and_then(|t| t.as_str()), Some("Bearer"));
        assert_eq!(v.get("expires_in").and_then(|e| e.as_i64()), Some(3600));
        assert_eq!(
            v.get("scope").and_then(|s| s.as_str()),
            Some("project:deploy")
        );
        let bearer = v
            .get("access_token")
            .and_then(|t| t.as_str())
            .expect("token");
        // The grant authenticates, on the policy resource, expiring ≤ 1 h out.
        let access = crate::authority::authenticate(&h.state.pool, bearer)
            .await
            .expect("db")
            .expect("live grant");
        assert!(access.allows(Scope::ProjectDeploy, Some("app"), None));
        assert!(!access.allows(Scope::ProjectDeploy, Some("other"), None));
        let expires: String = sqlx::query_scalar("SELECT expires_at FROM grant WHERE id = ?")
            .bind(&access.grant_id)
            .fetch_one(&h.state.pool)
            .await
            .expect("row");
        let ttl = crate::models::parse_time(&expires)
            .expect("time")
            .timestamp()
            - chrono::Utc::now().timestamp();
        assert!((3500..=3600).contains(&ttl), "ttl {ttl}");
        // Audited with the verified claims.
        let outcome: String = sqlx::query_scalar(
            "SELECT outcome FROM audit_log WHERE action = 'oauth.token' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(&h.state.pool)
        .await
        .expect("audit");
        assert!(outcome.starts_with("ok repo=o/r "), "{outcome}");
        assert!(outcome.contains("ref=refs/heads/main"), "{outcome}");
    }

    #[tokio::test]
    async fn exchange_failures_share_one_generic_error() {
        let h = Harness::new().await;
        let issuer = tk::spawn_issuer(tk::jwks_value()).await;
        seed_policy(&h, "o/r").await;
        let aud = h.state.config.public_api_origin();
        let bad = vec![
            // Expired token.
            tk::mint(&issuer, &aud, None, Some(serde_json::json!({"exp": 1}))),
            // Wrong audience.
            tk::mint(&issuer, "https://api.evil.test", None, None),
            // Wrong issuer.
            tk::mint("https://evil.test", &aud, None, None),
            // alg none.
            format!(
                "{}.",
                tk::parts(
                    &serde_json::json!({"alg": "none", "kid": "test-1"}),
                    &serde_json::json!({"iss": issuer, "aud": aud, "exp": 9999999999i64, "repository": "o/r"}),
                )
            ),
            // HS256 confusion with junk.
            tk::attach(
                &tk::parts(
                    &serde_json::json!({"alg": "HS256", "kid": "test-1"}),
                    &serde_json::json!({"iss": issuer, "aud": aud, "exp": 9999999999i64, "repository": "o/r"}),
                ),
                b"junkjunkjunkjunkjunkjunkjunkjn",
            ),
            // Unknown kid.
            tk::mint(
                &issuer,
                &aud,
                Some(serde_json::json!({"alg": "RS256", "kid": "nope"})),
                None,
            ),
            // Repository mismatch.
            tk::mint(
                &issuer,
                &aud,
                None,
                Some(serde_json::json!({"repository": "o/evil", "repository_id": 99})),
            ),
            // Ref pattern mismatch.
            tk::mint(
                &issuer,
                &aud,
                None,
                Some(serde_json::json!({"ref": "refs/heads/evil"})),
            ),
        ];
        for token in bad {
            let res = oidc_exchange_with_issuer(
                h.state.clone(),
                Some(token),
                Some(oidc::ID_TOKEN_TYPE.to_string()),
                &issuer,
            )
            .await
            .into_response();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
            let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
                .await
                .expect("body");
            invalid_grant(&bytes);
        }
        // Missing token and wrong subject token type: same generic error.
        for (token, token_type) in [
            (None, Some(oidc::ID_TOKEN_TYPE.to_string())),
            (
                Some("x.y.z".to_string()),
                Some("urn:ietf:params:oauth:token-type:access_token".to_string()),
            ),
        ] {
            let res = oidc_exchange_with_issuer(h.state.clone(), token, token_type, &issuer)
                .await
                .into_response();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
            let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
                .await
                .expect("body");
            invalid_grant(&bytes);
        }
    }

    #[tokio::test]
    async fn exchange_router_rejects_without_network() {
        let h = Harness::new().await;
        // Malformed subject token fails at shape-peek through the real
        // route: no JWKS fetch, no network, same generic error.
        let form = exchange_body("not-a-jwt", oidc::ID_TOKEN_TYPE);
        let (status, _, bytes) =
            req(&h, "POST", "/oauth/token", None, Some(&form), DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        invalid_grant(&bytes);
        // Wrong subject token type: same, before any fetch.
        let form = exchange_body("x.y.z", "urn:ietf:params:oauth:token-type:access_token");
        let (status, _, bytes) =
            req(&h, "POST", "/oauth/token", None, Some(&form), DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        invalid_grant(&bytes);
    }

    fn trust_body() -> serde_json::Value {
        serde_json::json!({
            "repository": "ryuzcorp/noite",
            "repository_id": 123,
            "ref_pattern": "refs/heads/main",
            "scopes": ["project:deploy"],
            "type": "project",
            "project_id": "app",
            "label": "ci",
        })
    }

    #[tokio::test]
    async fn trust_crud_gates_and_ceiling() {
        let h = Harness::new().await;
        // Anonymous and non-admin bearers refuse.
        let (status, _) =
            bearer_req(&h, "POST", "/api/v1/oidc-trust", None, Some(trust_body())).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let limited = limited_bearer(&h).await;
        let (status, _) = bearer_req(
            &h,
            "POST",
            "/api/v1/oidc-trust",
            Some(&limited),
            Some(trust_body()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = bearer_req(&h, "GET", "/api/v1/oidc-trust", Some(&limited), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Non-admins stop at the first gate; the per-scope ceiling below it
        // (`trust_exceeds_grant`) is defense-in-depth — an instance admin
        // wildcards every scope, so it cannot trigger while the gate holds.
        // Its unit coverage lives on `scopes_within_held`.
        let admin = admin_bearer(&h).await;
        // Shape failures refuse with 400.
        let mut bad_repo = trust_body();
        bad_repo["repository"] = serde_json::json!("o/*");
        let (status, _) = bearer_req(
            &h,
            "POST",
            "/api/v1/oidc-trust",
            Some(&admin),
            Some(bad_repo),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let mut admin_scope = trust_body();
        admin_scope["scopes"] = serde_json::json!(["instance:admin"]);
        let (status, _) = bearer_req(
            &h,
            "POST",
            "/api/v1/oidc-trust",
            Some(&admin),
            Some(admin_scope),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let mut instance = trust_body();
        instance["type"] = serde_json::json!("instance");
        instance.as_object_mut().expect("obj").remove("project_id");
        let (status, _) = bearer_req(
            &h,
            "POST",
            "/api/v1/oidc-trust",
            Some(&admin),
            Some(instance),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // Bare repository binding (neither ref nor workflow pin) refuses.
        let mut bare = trust_body();
        bare.as_object_mut().expect("obj").remove("ref_pattern");
        let (status, _) =
            bearer_req(&h, "POST", "/api/v1/oidc-trust", Some(&admin), Some(bare)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // Create, list, delete.
        let (status, bytes) = bearer_req(
            &h,
            "POST",
            "/api/v1/oidc-trust",
            Some(&admin),
            Some(trust_body()),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let created: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        let id = created
            .get("id")
            .and_then(|v| v.as_str())
            .expect("id")
            .to_string();
        assert_eq!(
            created.get("repository").and_then(|v| v.as_str()),
            Some("ryuzcorp/noite")
        );
        let (status, bytes) = bearer_req(&h, "GET", "/api/v1/oidc-trust", Some(&admin), None).await;
        assert_eq!(status, StatusCode::OK);
        let listed: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(listed.as_array().map(|a| a.len()), Some(1));
        let (status, _) = bearer_req(
            &h,
            "DELETE",
            &format!("/api/v1/oidc-trust/{id}"),
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = bearer_req(
            &h,
            "DELETE",
            "/api/v1/oidc-trust/does-not-exist",
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, bytes) = bearer_req(&h, "GET", "/api/v1/oidc-trust", Some(&admin), None).await;
        assert_eq!(status, StatusCode::OK);
        let listed: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(listed.as_array().map(|a| a.len()), Some(0));
    }

    #[tokio::test]
    async fn authorize_max_age_handoffs_and_continues_after_fresh_passkey() {
        let h = Harness::new().await;
        let (principal, cookie) = seed_admin(&h).await;
        let challenge = challenge_for(VERIFIER);
        let client_id = oauth::FIRST_PARTY_CLIENT_ID;
        let redirect = "https://app.noite.now/oauth/callback";
        let authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}&max_age=0",
            enc(client_id),
            enc(redirect),
            enc("project:read"),
            enc("ma1"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, headers, body) =
            req(&h, "GET", &authz, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(
            status,
            StatusCode::FOUND,
            "{}",
            String::from_utf8_lossy(&body)
        );
        let loc = location(&headers);
        assert!(
            loc.starts_with("http://id.localhost:9080/operator/authorize?"),
            "{loc}"
        );
        // The handoff state carries max_age=0 and the return URL carries the
        // signed freshness reference.
        let op_url = reqwest::Url::parse(&loc).expect("operator url");
        let mut return_to = None;
        let mut state = None;
        for (k, v) in op_url.query_pairs() {
            match k.as_ref() {
                "return_to" => return_to = Some(v.into_owned()),
                "state" => state = Some(v.into_owned()),
                _ => {}
            }
        }
        let return_to = return_to.expect("return_to");
        let state = state.expect("state");
        assert!(return_to.contains("max_age=0"), "{return_to}");
        assert!(return_to.contains("auth_ref="), "{return_to}");
        let master = h.state.config.require_master_key().expect("master");
        let verified =
            crate::authority::operator::verify_handoff_state(master, &state).expect("state");
        assert_eq!(verified.max_age, Some(0));

        // The hand-off nonce cookie binds the callback to this browser.
        let handoff_cookie = headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(|value| value.split(';').next().unwrap_or_default().to_string())
            .find(|pair| pair.starts_with(crate::authority::operator::HANDOFF_COOKIE_PREFIX))
            .expect("handoff nonce cookie");

        // A fresh passkey session asserted after the handoff started satisfies
        // the id operator's max_age=0 check.
        let linked_user: String = sqlx::query_scalar(
            "SELECT identity_user_id FROM principal_identity WHERE principal_id = ?",
        )
        .bind(&principal)
        .fetch_one(&h.state.pool)
        .await
        .expect("linked user");
        let mut conn = h.state.pool.acquire().await.expect("conn");
        let (_, id_token) = crate::identity::store::create_session(
            &mut conn,
            &linked_user,
            crate::identity::store::AUTH_PASSKEY,
        )
        .await
        .expect("identity session");
        drop(conn);
        let asserted_after = (verified.issued_at + chrono::Duration::seconds(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("UPDATE identity_session SET created_at = ? WHERE token_digest = ?")
            .bind(&asserted_after)
            .bind(crate::identity::store::digest(&id_token))
            .execute(&h.state.pool)
            .await
            .expect("session assertion time");

        let op_path = format!(
            "/operator/authorize?return_to={}&state={}",
            enc(&return_to),
            enc(&state)
        );
        let op_res = h
            .router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(&op_path)
                    .header("host", "id.localhost:9080")
                    .header(
                        "cookie",
                        format!("{}={id_token}", crate::identity::store::SESSION_COOKIE),
                    )
                    .body(axum::body::Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(op_res.status(), StatusCode::FOUND, "{:?}", op_res.headers());
        let callback_loc = op_res
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .expect("callback location")
            .to_string();
        let callback_url = reqwest::Url::parse(&callback_loc).expect("callback url");
        let mut code = None;
        let mut callback_state = None;
        for (k, v) in callback_url.query_pairs() {
            match k.as_ref() {
                "code" => code = Some(v.into_owned()),
                "state" => callback_state = Some(v.into_owned()),
                _ => {}
            }
        }
        let callback_path = format!(
            "/auth/callback?code={}&state={}",
            enc(code.as_deref().expect("code")),
            enc(callback_state.as_deref().expect("state"))
        );
        let callback_res = h
            .router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(&callback_path)
                    .header("host", "api.localhost:9080")
                    .header("cookie", &handoff_cookie)
                    .body(axum::body::Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(
            callback_res.status(),
            StatusCode::FOUND,
            "{:?}",
            callback_res.headers()
        );
        let landed = callback_res
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .expect("landed")
            .to_string();
        let operator_cookie = callback_res
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(|value| value.split(';').next().unwrap_or_default().to_string())
            .find(|pair| pair.starts_with("__Host-noite_session="))
            .expect("operator session cookie");
        let operator_token = operator_cookie
            .strip_prefix("__Host-noite_session=")
            .expect("operator token");
        let carried_auth_time: i64 =
            sqlx::query_scalar("SELECT auth_time FROM auth_session WHERE token_digest = ?")
                .bind(crate::authority::bearer_digest(operator_token))
                .fetch_one(&h.state.pool)
                .await
                .expect("operator auth_time");
        let expected_assertion = crate::models::parse_time(&asserted_after)
            .expect("assertion time")
            .timestamp_millis();
        assert_eq!(carried_auth_time, expected_assertion);
        let landed_path = {
            let url = reqwest::Url::parse(&landed).expect("landed url");
            format!(
                "{}{}",
                url.path(),
                url.query().map(|q| format!("?{q}")).unwrap_or_default()
            )
        };
        let continued = h
            .router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(&landed_path)
                    .header("host", "api.localhost:9080")
                    .header("cookie", &operator_cookie)
                    .body(axum::body::Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(
            continued.status(),
            StatusCode::OK,
            "max_age continuation must not hand off again"
        );
        let body = axum::body::to_bytes(continued.into_body(), 1 << 20)
            .await
            .expect("body");
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("Authorize access"), "{body}");
        assert!(body.contains("name=\"max_age\" value=\"0\""), "{body}");
        assert!(body.contains("name=\"auth_ref\""), "{body}");
        h.finish().await;
    }

    #[tokio::test]
    async fn authorize_max_age_zero_rejects_plain_signin_continuation() {
        let h = Harness::new().await;
        let (principal, cookie) = seed_admin(&h).await;
        let challenge = challenge_for(VERIFIER);
        let client_id = oauth::FIRST_PARTY_CLIENT_ID;
        let redirect = "https://app.noite.now/oauth/callback";
        let authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}&max_age=0",
            enc(client_id),
            enc(redirect),
            enc("project:read"),
            enc("ma-bypass"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, headers, body) =
            req(&h, "GET", &authz, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(
            status,
            StatusCode::FOUND,
            "{}",
            String::from_utf8_lossy(&body)
        );
        let loc = location(&headers);
        let op_url = reqwest::Url::parse(&loc).expect("operator url");
        let return_to = op_url
            .query_pairs()
            .find_map(|(k, v)| (k == "return_to").then(|| v.into_owned()))
            .expect("return_to");
        let ref_url = reqwest::Url::parse(&return_to).expect("auth_ref url");
        let ref_path = format!(
            "{}{}",
            ref_url.path(),
            ref_url.query().map(|q| format!("?{q}")).unwrap_or_default()
        );
        assert!(ref_path.contains("max_age=0"), "{ref_path}");
        assert!(ref_path.contains("auth_ref="), "{ref_path}");

        let linked_user: String = sqlx::query_scalar(
            "SELECT identity_user_id FROM principal_identity WHERE principal_id = ?",
        )
        .bind(&principal)
        .fetch_one(&h.state.pool)
        .await
        .expect("linked user");
        let mut conn = h.state.pool.acquire().await.expect("conn");
        let (_, id_token) = crate::identity::store::create_session(
            &mut conn,
            &linked_user,
            crate::identity::store::AUTH_PASSKEY,
        )
        .await
        .expect("identity session");
        drop(conn);
        let stale_asserted = (chrono::Utc::now() - chrono::Duration::minutes(5))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("UPDATE identity_session SET created_at = ? WHERE token_digest = ?")
            .bind(&stale_asserted)
            .bind(crate::identity::store::digest(&id_token))
            .execute(&h.state.pool)
            .await
            .expect("stale session time");

        // A plain `/auth/signin` round trip for the URL carrying `auth_ref`
        // must not satisfy max_age: the new runner session only carries the
        // stale passkey assertion time.
        let (status, signin_headers, _) = req(
            &h,
            "GET",
            &format!("/auth/signin?next={}", enc(&ref_path)),
            Some(&cookie),
            None,
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        let signin_loc = location(&signin_headers);
        let handoff_cookie = signin_headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(|value| value.split(';').next().unwrap_or_default().to_string())
            .find(|pair| pair.starts_with(crate::authority::operator::HANDOFF_COOKIE_PREFIX))
            .expect("handoff nonce cookie");
        let handoff_url = reqwest::Url::parse(&signin_loc).expect("signin handoff url");
        let mut signin_return_to = None;
        let mut signin_state = None;
        for (k, v) in handoff_url.query_pairs() {
            match k.as_ref() {
                "return_to" => signin_return_to = Some(v.into_owned()),
                "state" => signin_state = Some(v.into_owned()),
                _ => {}
            }
        }
        let signin_return_to = signin_return_to.expect("signin return_to");
        let signin_state = signin_state.expect("signin state");
        assert_eq!(signin_return_to, return_to);

        let op_path = format!(
            "/operator/authorize?return_to={}&state={}",
            enc(&signin_return_to),
            enc(&signin_state)
        );
        let op_res = h
            .router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(&op_path)
                    .header("host", "id.localhost:9080")
                    .header(
                        "cookie",
                        format!("{}={id_token}", crate::identity::store::SESSION_COOKIE),
                    )
                    .body(axum::body::Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(op_res.status(), StatusCode::FOUND, "{:?}", op_res.headers());
        let callback_loc = op_res
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .expect("callback location")
            .to_string();
        let callback_url = reqwest::Url::parse(&callback_loc).expect("callback url");
        let mut code = None;
        let mut callback_state = None;
        for (k, v) in callback_url.query_pairs() {
            match k.as_ref() {
                "code" => code = Some(v.into_owned()),
                "state" => callback_state = Some(v.into_owned()),
                _ => {}
            }
        }
        let callback_path = format!(
            "/auth/callback?code={}&state={}",
            enc(code.as_deref().expect("code")),
            enc(callback_state.as_deref().expect("state"))
        );
        let callback_res = h
            .router
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(&callback_path)
                    .header("host", "api.localhost:9080")
                    .header("cookie", &handoff_cookie)
                    .body(axum::body::Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(
            callback_res.status(),
            StatusCode::FOUND,
            "{:?}",
            callback_res.headers()
        );
        let landed = callback_res
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .expect("landed")
            .to_string();
        assert_eq!(landed, return_to);
        let plain_operator_cookie = callback_res
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(|value| value.split(';').next().unwrap_or_default().to_string())
            .find(|pair| pair.starts_with("__Host-noite_session="))
            .expect("operator session cookie");

        let (status, ref_headers, _) = req(
            &h,
            "GET",
            &ref_path,
            Some(&plain_operator_cookie),
            None,
            DASH_ORIGIN,
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
        assert!(
            location(&ref_headers).starts_with("http://id.localhost:9080/operator/authorize?"),
            "stale assertion must trigger a fresh hand-off"
        );
        h.finish().await;
    }

    fn workload_body(project_id: &str) -> serde_json::Value {
        serde_json::json!({
            "project_id": project_id,
            "scopes": ["project:deploy"],
        })
    }

    /// A Cello-shaped fleet stub on loopback: account + federated discovery
    /// plus JWKS, with the recorded issuer derived from the bound port.
    async fn spawn_workload_fleet(
        account: &str,
        jwks: serde_json::Value,
    ) -> (u16, String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let port = listener.local_addr().expect("addr").port();
        let issuer = format!("http://127.0.0.1:{port}/_cello/oidc/accounts/{account}");
        let federated = format!("{issuer}/federated");
        let account_path = format!("/_cello/oidc/accounts/{account}");
        let serve_issuer = issuer.clone();
        let serve_federated = federated.clone();
        let app = axum::Router::new()
            .route(
                &format!("{account_path}/.well-known/openid-configuration"),
                axum::routing::get(move || {
                    let issuer = serve_issuer.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "issuer": issuer,
                            "jwks_uri": "https://public.example.test/jwks.json",
                        }))
                    }
                }),
            )
            .route(
                &format!("{account_path}/federated/.well-known/openid-configuration"),
                axum::routing::get(move || {
                    let issuer = serve_federated.clone();
                    async move {
                        axum::Json(serde_json::json!({
                            "issuer": issuer,
                            "jwks_uri": "https://public.example.test/jwks.json",
                        }))
                    }
                }),
            )
            .route(
                &format!("{account_path}/.well-known/jwks.json"),
                axum::routing::get(move || {
                    let jwks = jwks.clone();
                    async move { axum::Json(jwks) }
                }),
            );
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (port, issuer, handle)
    }

    /// A live project whose production deploy recorded `issuer`/`subject`.
    async fn seed_workload_project(
        h: &Harness,
        slug: &str,
        port: u16,
        issuer: &str,
        subject: &str,
    ) -> String {
        let app = h.seed_app(slug).await;
        sqlx::query("UPDATE app SET listen_port = ? WHERE id = ?")
            .bind(i64::from(port))
            .bind(&app.id)
            .execute(&h.state.pool)
            .await
            .expect("fleet port");
        let deploy = crate::db::upsert_deploy(
            &h.state.pool,
            None,
            &app.id,
            None,
            crate::models::DeployStatus::Deploying,
            Some("abc1234"),
            "deploying\n",
        )
        .await
        .expect("deploying");
        crate::db::upsert_deploy(
            &h.state.pool,
            Some(&deploy.id),
            &app.id,
            None,
            crate::models::DeployStatus::Success,
            Some("abc1234"),
            "deploy complete\n",
        )
        .await
        .expect("success");
        sqlx::query(
            "UPDATE deploy SET workload_issuer = ?, workload_federated_issuer = ?, workload_subject = ? WHERE id = ?",
        )
        .bind(issuer)
        .bind(format!("{issuer}/federated"))
        .bind(subject)
        .bind(&deploy.id)
        .execute(&h.state.pool)
        .await
        .expect("stamp");
        app.id
    }

    async fn seed_workload_policy(h: &Harness, project_id: &str) {
        let mut conn = h.state.pool.acquire().await.expect("acquire");
        let principal = oidc::ensure_workload_principal(&mut conn, project_id)
            .await
            .expect("principal");
        oidc::upsert_workload_policy(
            &mut conn,
            &oidc::NewWorkloadPolicy {
                project_id: project_id.to_string(),
                scopes: vec![Scope::ProjectDeploy],
            },
            &principal,
        )
        .await
        .expect("policy");
    }

    const WORKLOAD_SUB: &str = "worker:0123456789abcdef0123456789abcdef";

    fn workload_token(issuer: &str, aud: &str, sub: &str) -> String {
        tk::mint(
            issuer,
            aud,
            None,
            Some(serde_json::json!({
                "sub": sub,
                "jti": format!("jti-{}", crate::models::new_id()),
            })),
        )
    }

    #[tokio::test]
    async fn workload_trust_crud_gates_and_replaces() {
        let h = Harness::new().await;
        let app = h.seed_app("shop").await;
        // Anonymous and non-admin bearers refuse.
        let (status, _) = bearer_req(
            &h,
            "POST",
            "/api/v1/workload-trust",
            None,
            Some(workload_body(&app.id)),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let limited = limited_bearer(&h).await;
        let (status, _) = bearer_req(
            &h,
            "POST",
            "/api/v1/workload-trust",
            Some(&limited),
            Some(workload_body(&app.id)),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) =
            bearer_req(&h, "GET", "/api/v1/workload-trust", Some(&limited), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let admin = admin_bearer(&h).await;
        // Unknown project, unknown scope, and empty scopes refuse.
        let mut ghost = workload_body("does-not-exist");
        ghost["scopes"] = serde_json::json!(["project:deploy"]);
        let (status, _) = bearer_req(
            &h,
            "POST",
            "/api/v1/workload-trust",
            Some(&admin),
            Some(ghost),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let mut bad_scope = workload_body(&app.id);
        bad_scope["scopes"] = serde_json::json!(["instance:admin"]);
        let (status, _) = bearer_req(
            &h,
            "POST",
            "/api/v1/workload-trust",
            Some(&admin),
            Some(bad_scope),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let mut empty = workload_body(&app.id);
        empty["scopes"] = serde_json::json!([]);
        let (status, _) = bearer_req(
            &h,
            "POST",
            "/api/v1/workload-trust",
            Some(&admin),
            Some(empty),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // Create, then a second POST replaces instead of stacking.
        let (status, bytes) = bearer_req(
            &h,
            "POST",
            "/api/v1/workload-trust",
            Some(&admin),
            Some(workload_body(&app.id)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let created: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        let id = created
            .get("id")
            .and_then(|v| v.as_str())
            .expect("id")
            .to_string();
        assert_eq!(
            created.get("project_id").and_then(|v| v.as_str()),
            Some(app.id.as_str())
        );
        let mut replaced = workload_body(&app.id);
        replaced["scopes"] = serde_json::json!(["project:read"]);
        let (status, bytes) = bearer_req(
            &h,
            "POST",
            "/api/v1/workload-trust",
            Some(&admin),
            Some(replaced),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let again: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(again.get("id").and_then(|v| v.as_str()), Some(id.as_str()));
        assert_eq!(
            again
                .get("scopes")
                .and_then(|v| v.as_array())
                .map(|a| a.len()),
            Some(1)
        );
        let (status, bytes) =
            bearer_req(&h, "GET", "/api/v1/workload-trust", Some(&admin), None).await;
        assert_eq!(status, StatusCode::OK);
        let listed: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(listed.as_array().map(|a| a.len()), Some(1));
        // Delete, then delete-again 404s.
        let (status, _) = bearer_req(
            &h,
            "DELETE",
            &format!("/api/v1/workload-trust/{id}"),
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = bearer_req(
            &h,
            "DELETE",
            &format!("/api/v1/workload-trust/{id}"),
            Some(&admin),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        h.finish().await;
    }

    #[tokio::test]
    async fn workload_exchange_mints_project_grant_and_replay_refuses() {
        let h = Harness::new().await;
        let (_port, issuer, _handle) = spawn_workload_fleet("noite-p-work", tk::jwks_value()).await;
        let port: u16 = issuer
            .split("127.0.0.1:")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .and_then(|p| p.parse().ok())
            .expect("stub port");
        let app_id = seed_workload_project(&h, "shop", port, &issuer, WORKLOAD_SUB).await;
        seed_workload_policy(&h, &app_id).await;
        let aud = h.state.config.public_api_origin();
        let token = workload_token(&issuer, &aud, WORKLOAD_SUB);
        let form = exchange_body(&token, oidc::ID_TOKEN_TYPE);
        let (status, _, bytes) =
            req(&h, "POST", "/oauth/token", None, Some(&form), DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(v.get("token_type").and_then(|t| t.as_str()), Some("Bearer"));
        assert_eq!(
            v.get("scope").and_then(|s| s.as_str()),
            Some("project:deploy")
        );
        // Capped by the 5-minute token, not the hour.
        let expires_in = v.get("expires_in").and_then(|e| e.as_i64()).expect("ttl");
        assert!((290..=300).contains(&expires_in), "ttl {expires_in}");
        let bearer = v
            .get("access_token")
            .and_then(|t| t.as_str())
            .expect("token");
        let access = crate::authority::authenticate(&h.state.pool, bearer)
            .await
            .expect("db")
            .expect("live grant");
        assert!(access.allows(Scope::ProjectDeploy, Some(&app_id), None));
        assert!(!access.allows(Scope::ProjectDeploy, Some("other"), None));
        assert!(!access.allows(Scope::InstanceAdmin, None, None));
        let outcome: String = sqlx::query_scalar(
            "SELECT outcome FROM audit_log WHERE action = 'oauth.token' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(&h.state.pool)
        .await
        .expect("audit");
        assert!(
            outcome.starts_with("ok sub=worker:0123456789abcdef0123456789abcdef jti=jti-"),
            "{outcome}"
        );
        // Replay the same token: the `jti` is spent.
        let form = exchange_body(&token, oidc::ID_TOKEN_TYPE);
        let (status, _, bytes) =
            req(&h, "POST", "/oauth/token", None, Some(&form), DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        invalid_grant(&bytes);
        // Wrong subject: same issuer, unrecorded worker.
        let wrong = workload_token(&issuer, &aud, "worker:ffffffffffffffffffffffffffffffff");
        let form = exchange_body(&wrong, oidc::ID_TOKEN_TYPE);
        let (status, _, bytes) =
            req(&h, "POST", "/oauth/token", None, Some(&form), DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        invalid_grant(&bytes);
        h.finish().await;
    }

    #[tokio::test]
    async fn workload_exchange_refuses_without_policy_or_identity() {
        let h = Harness::new().await;
        let (_port, issuer, _handle) = spawn_workload_fleet("noite-p-work", tk::jwks_value()).await;
        let port: u16 = issuer
            .split("127.0.0.1:")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .and_then(|p| p.parse().ok())
            .expect("stub port");
        let aud = h.state.config.public_api_origin();
        // Recorded identity but no policy: default refuses.
        let app_id = seed_workload_project(&h, "shop", port, &issuer, WORKLOAD_SUB).await;
        let _ = app_id;
        let form = exchange_body(
            &workload_token(&issuer, &aud, WORKLOAD_SUB),
            oidc::ID_TOKEN_TYPE,
        );
        let (status, _, bytes) =
            req(&h, "POST", "/oauth/token", None, Some(&form), DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        invalid_grant(&bytes);
        // Policy but a token for an unrecorded issuer: refuses.
        seed_workload_policy(&h, "ghost-app").await;
        let ghost = workload_token(
            "https://ghost.example/_cello/oidc/accounts/noite-p-ghost",
            &aud,
            WORKLOAD_SUB,
        );
        let form = exchange_body(&ghost, oidc::ID_TOKEN_TYPE);
        let (status, _, bytes) =
            req(&h, "POST", "/oauth/token", None, Some(&form), DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        invalid_grant(&bytes);
        h.finish().await;
    }

    #[tokio::test]
    async fn authorize_max_age_invalid_is_invalid_request() {
        let h = Harness::new().await;
        let (_principal, cookie) = seed_admin(&h).await;
        let challenge = challenge_for(VERIFIER);
        let redirect = "https://app.noite.now/oauth/callback";
        let authz = format!(
            "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&resource={}&max_age=-1",
            enc(oauth::FIRST_PARTY_CLIENT_ID),
            enc(redirect),
            enc("project:read"),
            enc("ma2"),
            enc(&challenge),
            enc("noite:instance"),
        );
        let (status, headers, _) = req(&h, "GET", &authz, Some(&cookie), None, DASH_ORIGIN).await;
        assert_eq!(status, StatusCode::FOUND);
        let loc = location(&headers);
        assert!(loc.starts_with(redirect), "{loc}");
        assert!(loc.contains("error=invalid_request"), "{loc}");
        h.finish().await;
    }
}
