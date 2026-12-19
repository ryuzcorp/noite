//! Browser login + token auth for the stock CLI.
//!
//! Flow (mirrors the Void platform's PKCE login, minus the OAuth
//! providers this install does not have):
//!
//! 1. `GET /auth/login?redirect=<localhost callback>&provider=noite&code_challenge=…`
//!    renders the runner-owned approval page and records the request.
//! 2. The operator approves in the browser or headless:
//!    - Human path: a live passkey session on the page offers one-click
//!      consent (`POST /auth/login/decision`, session + same-origin
//!      gated); otherwise the page links to `/auth/signin?next=<login URL>`.
//!      The grant, caps, and audit match the headless path exactly — only
//!      the approver credential differs.
//!    - Headless/break-glass path: `POST /auth/cli/approve` with the
//!      runner bearer or an already-paired instance grant — exactly the
//!      pairing trust shape (stack spec §4.3): no credential crosses the wire,
//!      the approval is explicit and audited.
//! 3. The page sends the browser to `redirect + &code=<one-time>`; the CLI
//!    `POST`s `/auth/cli/token {code, state, code_verifier}` and receives a
//!    runner grant bearer. The code is single-use, the challenge is S256,
//!    and `state` must match the callback the CLI parked.
//!
//! Human grants are instance-scoped (the operator's own box);
//! `void project token create` mints project-scoped CI grants. One
use axum::{
    extract::{ConnectInfo, Extension, Form, OriginalUri, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{net::SocketAddr, sync::LazyLock, time::Duration, time::Instant};

use crate::{
    api::farol_ingest::KeyRateLimiter,
    authority::{self, Access, Resource, Scope},
    models::now_iso,
    AppState,
};

use super::{err, projects::app_or_404, schema::apply_schema};

/// Label of the grant a successful `POST /auth/cli/token` mints. Login
/// grants are instance-wide by design — which is why they must never
/// approve further logins (a leaked login grant would otherwise mint its
/// own replacements): approval needs a grant minted anywhere else.
pub(crate) const LOGIN_GRANT_LABEL: &str = "void cli login";

/// Scopes a human (browser-login) grant carries: everything the CLI needs
/// on the operator's own install — project work plus project lifecycle and
/// custom-domain management — nothing instance-admin.
pub(crate) const HUMAN_SCOPES: [Scope; 8] = [
    Scope::ProjectRead,
    Scope::ProjectDeploy,
    Scope::ProjectPreview,
    Scope::ProjectReplay,
    Scope::ProjectDataRead,
    Scope::ProjectDataWrite,
    Scope::InstanceProjects,
    Scope::InstanceDomains,
];

/// Scopes a `void project token create` CI grant carries on its project.
pub(crate) const PROJECT_TOKEN_SCOPES: [Scope; 4] = [
    Scope::ProjectRead,
    Scope::ProjectDeploy,
    Scope::ProjectDataRead,
    Scope::ProjectDataWrite,
];
/// A browser-login request lives this long: the approval page polls inside
/// it, and status, approve, and token all refuse older rows (B5).
const LOGIN_REQUEST_TTL_SECS: i64 = 600;
/// A one-click consent decision only covers a fresh request: the operator
/// just ran `void login` on this computer. Older than this, the request is
/// a replayed link or an abandoned attempt, not fresh intent — and consent
/// without a requester binding must not bless it. The CLI polls every 1.5 s,
/// so this never trips a live flow.
const DECISION_MAX_AGE_SECS: i64 = 300;
/// A login grant never outlives the install default, no matter how
/// long-lived the approving grant is (B3).
const LOGIN_GRANT_TTL_DAYS: i64 = 30;
/// Unapproved, unexpired login rows past this count refuse new requests.
/// Rows are tiny and every insert prunes the expired and consumed ones, so
/// the global bound is high: it caps storage, not callers. Caller abuse is
/// stopped per client IP below, so one flooder cannot spend the install's
/// whole budget (B5).
const MAX_LOGIN_PENDING: i64 = 10_000;
/// One client IP may open this many login requests per ten minutes. The
/// browser flow needs one `GET /auth/login` per `void connect`; anything
/// past this is a flood or a bug. Applies only where the edge can tell
/// clients apart (see `edge_sees_clients`): behind an unlisted proxy every
/// request arrives from one address and a per-IP bound would throttle the
/// whole install as one client.
const LOGIN_IP_BUDGET: u32 = 30;
const LOGIN_IP_WINDOW: Duration = Duration::from_secs(600);
/// Per-IP login-request bound, shared by every worker thread: one bucket per
/// client IP, so a flood from one address spends only its own budget.
static LOGIN_IP_LIMITER: LazyLock<KeyRateLimiter> =
    LazyLock::new(|| KeyRateLimiter::with_budget(LOGIN_IP_BUDGET, LOGIN_IP_WINDOW));

/// The client address a login request is keyed by, or `None` when there is
/// no address worth its own bucket. Caddy always reaches the runner over
/// loopback (`API_UPSTREAM` is `127.0.0.1:8080`), so a loopback peer is
/// Caddy itself: the `X-Noite-Client-Ip` header it set (overwriting
/// anything the client sent) from its own `{client_ip}` is the visitor a
/// flood must be keyed by. Any other peer is a client talking to the runner
/// directly, and its own address is the only thing it cannot lie about.
/// `X-Forwarded-For` and `CF-Connecting-IP` are never read here: Caddy
/// passes the latter through untouched, so either would be a self-asserted
/// bucket key. With no peer address (router unit tests driving handlers via
/// `oneshot`), the header is all there is.
///
/// A header holding a loopback or private address means Caddy could not
/// resolve a real client (an unlisted proxy in front, a direct loopback
/// hit): keying by it would throttle the whole install as one client, so
/// there is no bucket and the global pending cap below is the only bound.
fn client_ip(headers: &HeaderMap, peer: Option<SocketAddr>) -> Option<String> {
    fn header_ip(headers: &HeaderMap) -> Option<String> {
        headers
            .get("x-noite-client-ip")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| s.parse::<std::net::IpAddr>().is_ok())
            .map(str::to_string)
    }
    match peer {
        Some(addr) if addr.ip().to_canonical().is_loopback() => {
            header_ip(headers).filter(|ip| is_visitor_ip(ip))
        }
        Some(addr) => Some(addr.ip().to_canonical().to_string()),
        // No peer (tests): the header is the only client signal.
        None => header_ip(headers).filter(|ip| is_visitor_ip(ip)),
    }
}

/// Whether a header address can be a real visitor. Loopback and private
/// (and link-local/unspecified) addresses are where Caddy's `{client_ip}`
/// lands when no trusted proxy or forwarding header resolved one — its own
/// peer, not a client — so they must not share one bucket. Documentation
/// and other reserved ranges still key normally: they are syntactically
/// remote, and tests use them as visitor stand-ins.
pub(crate) fn is_visitor_ip(raw: &str) -> bool {
    let Ok(ip) = raw.parse::<std::net::IpAddr>() else {
        return false;
    };
    // `::ffff:127.0.0.1` is loopback too: canonicalize IPv4-mapped forms.
    match ip.to_canonical() {
        std::net::IpAddr::V4(v4) => {
            !(v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified())
        }
        std::net::IpAddr::V6(v6) => {
            !(v6.is_loopback()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.is_unspecified())
        }
    }
}

/// The direct peer address, when the server provides it. Production serves
/// with `into_make_service_with_connect_info`, so `ConnectInfo` is present;
/// router unit tests driving handlers via `oneshot` carry no peer, and a
/// bare `ConnectInfo` extractor would reject those requests outright.
/// (`Option<ConnectInfo<_>>` is not a valid extractor in axum 0.8: only
/// `OptionalFromRequestParts` extractors compose with `Option`.)
pub(crate) struct MaybePeer(pub(crate) Option<SocketAddr>);

impl<S> axum::extract::FromRequestParts<S> for MaybePeer
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|info| info.0),
        ))
    }
}

/// Escape for HTML text/attribute interpolation on the approval page.
fn html_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

/// Escape for a JSON string embedded in `<script>`: `serde_json` leaves
/// `</script>` intact, so `<`, `>`, `&` become `\uXXXX` sequences (B4).
/// The result still parses as the same JSON string.
fn json_for_script(value: &serde_json::Value) -> String {
    serde_json::to_string(value)
        .unwrap_or_default()
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
}

/// Parse an RFC 3339 millis timestamp from a grant/login row.
fn parse_time(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|t| t.with_timezone(&chrono::Utc))
}

/// Cap a requested token expiry at the caller's own expiry (a minted token
/// never outlives the grant that minted it, B1) and at the sane range.
fn capped_expiry(requested_days: Option<i64>, caller_expires_at: Option<&str>) -> String {
    let days = requested_days.unwrap_or(365).clamp(1, 365);
    let mut expiry = chrono::Utc::now() + chrono::Duration::days(days);
    if let Some(raw) = caller_expires_at {
        if let Some(caller) = parse_time(raw) {
            if caller < expiry {
                expiry = caller;
            }
        }
    }
    expiry.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn hex32() -> String {
    let bytes: [u8; 16] = rand::random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn digest(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    super::hex(hasher.finalize().as_slice())
}

fn pkce_challenge(verifier: &str) -> String {
    use base64::Engine as _; // keep
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hasher.finalize())
}

fn is_verifier(value: &str) -> bool {
    (43..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~'))
}

/// A localhost `http` URL the CLI parked its callback on. Hand-rolled:
/// the shape is fixed (`http://localhost|127.0.0.1|[::1][:port]/…?...`),
/// and a general URL parser is not worth a new dependency. Returns the
/// callback `state` the token exchange must echo. Rejects userinfo (`@`),
/// backslashes, and anything but the `http` scheme, so a loopback-looking
/// prefix can never smuggle an external host past the check (B4).
fn localhost_callback_state(redirect: &str) -> Option<String> {
    if redirect.len() > 2048 || redirect.bytes().any(|b| b == b'\\') {
        return None;
    }
    let rest = redirect.strip_prefix("http://")?;
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    // No userinfo, no empty host: `localhost:1@evil.com` fails closed here.
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    // Strip one trailing :port (bracketed v6 keeps its colons).
    let host_only = if authority.starts_with('[') {
        authority
            .split(']')
            .next()
            .unwrap_or("")
            .strip_prefix('[')
            .unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if !matches!(host_only, "localhost" | "127.0.0.1" | "::1") {
        return None;
    }
    let query = redirect.split_once('?')?.1;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "state" && !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

async fn audit(
    pool: &sqlx::SqlitePool,
    access: &Access,
    action: &str,
    project_id: Option<&str>,
    target_id: Option<&str>,
    outcome: &str,
) {
    let entry = authority::AuditEntry {
        actor_id: access.principal_id.clone(),
        grant_id: access.grant_id.clone(),
        action: action.to_string(),
        project_id: project_id.map(str::to_string),
        target_id: target_id.map(str::to_string),
        sha: None,
        scopes: access.scopes.clone(),
        outcome: outcome.to_string(),
    };
    if let Err(e) = authority::write_audit(pool, &entry).await {
        tracing::warn!(%e, action, "void audit write failed");
    }
}

#[derive(Deserialize)]
pub struct LoginQuery {
    redirect: Option<String>,
    provider: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
}

/// Percent-encode one query value (the `?next=` sign-in link carries the
/// full login URL; `redirect` is caller-controlled and must not break it).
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

/// The principal behind the browser's live passkey session, if any:
/// `(principal_id, display)`. Unknown, revoked, expired, and
/// disabled-principal sessions all read as `None` — the page falls back to
/// the headless instructions instead of distinguishing session failures.
async fn browser_session(state: &AppState, headers: &HeaderMap) -> Option<(String, String)> {
    let token = crate::api::farol_auth::session_token_from(headers)?;
    let info = crate::authority::load_session(&state.pool, &token)
        .await
        .ok()??;
    Some((info.principal_id, info.principal_display))
}

/// The principal's held access for a login decision, minus operator-session
/// grants: a short-lived operator session carries the InstanceAdmin wildcard
/// but is not a standing human approval credential (mirrors
/// `operator::shared::admin_standing_conn`).
async fn login_held_access(
    pool: &sqlx::SqlitePool,
    principal_id: &str,
) -> Result<Vec<Access>, sqlx::Error> {
    let held = crate::authority::held_access(pool, principal_id).await?;
    let sessions: std::collections::HashSet<String> = sqlx::query_scalar::<_, String>(
        "SELECT id FROM grant WHERE principal_id = ? AND label = ?",
    )
    .bind(principal_id)
    .bind(super::operator_core::OPERATOR_SESSION_LABEL)
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    Ok(held
        .into_iter()
        .filter(|a| !sessions.contains(&a.grant_id))
        .collect())
}

/// The scopes a session approval would mint: the CLI's needs capped to the
/// instance-wide holdings in the principal's held union (standing
/// entitlements plus live bearers). The decision endpoint re-derives this;
/// the page only displays it.
async fn consent_preview(pool: &sqlx::SqlitePool, principal_id: &str) -> Vec<Scope> {
    let held = login_held_access(pool, principal_id)
        .await
        .unwrap_or_default();
    HUMAN_SCOPES
        .iter()
        .filter(|s| {
            held.iter().any(|a| {
                a.resource == Resource::Instance && login_scope_held(&a.scopes, &a.resource, **s)
            })
        })
        .copied()
        .collect()
}

/// Whether an approver's holding carries `scope` for a login grant. An
/// instance-scoped `instance:admin` wildcard holds every scope (matching
/// [`Access::allows`]); every other approver is capped to its exact scopes.
fn login_scope_held(scopes: &[Scope], resource: &Resource, scope: Scope) -> bool {
    (resource == &Resource::Instance && scopes.contains(&Scope::InstanceAdmin))
        || scopes.contains(&scope)
}

/// The approval page: shows the request, polls for approval, then hands the
/// browser to the CLI's localhost callback with the one-time code.
pub async fn login_page_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: MaybePeer,
    OriginalUri(uri): OriginalUri,
    Query(query): Query<LoginQuery>,
) -> impl IntoResponse {
    let Some(redirect) = query.redirect.filter(|r| !r.is_empty()) else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "redirect parameter is required".into(),
        );
    };
    let Some(cli_state) = localhost_callback_state(&redirect) else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "redirect must be a localhost URL carrying callback state".into(),
        );
    };
    if query.provider.as_deref() != Some("noite") {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "unknown login provider (this platform offers `noite`)".into(),
        );
    }
    let (Some(challenge), Some(method)) = (query.code_challenge, query.code_challenge_method)
    else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "code_challenge is required".into(),
        );
    };
    if method != "S256"
        || challenge.is_empty()
        || challenge.len() > 128
        || !challenge
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "code_challenge_method must be S256".into(),
        );
    }
    // Per-IP bound first: where the edge can tell clients apart, a flood
    // from one address spends only its own budget and never the install's.
    // Behind an unlisted proxy every request shares one peer address, so
    // the per-IP bound stays off there and only the global cap applies.
    // Even where the edge sees clients, a loopback/private header means
    // Caddy resolved no real visitor: no per-IP bucket (one shared bucket
    // would throttle the whole install as one client), just the global cap.
    if state.config.edge_sees_clients() {
        if let Some(ip) = client_ip(&headers, peer.0) {
            if let Err(retry_after) = LOGIN_IP_LIMITER.decision(&ip, Instant::now()) {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(
                        axum::http::header::RETRY_AFTER,
                        retry_after.as_secs().max(1).to_string(),
                    )],
                    Json(serde_json::json!({
                        "error": "temporarily_unavailable",
                        "message": "too many login requests from this address",
                    })),
                )
                    .into_response();
            }
        }
    }

    // A human needs a signed-in operator session before this approval page:
    // bounce through Noite ID's operator hand-off and return here.
    let session = browser_session(&state, &headers).await;
    if session.is_none() {
        let return_to = uri
            .path_and_query()
            .map(|p| p.as_str().to_string())
            .unwrap_or_else(|| "/auth/login".to_string());
        return crate::api::farol_auth::start_operator_handoff(
            &state,
            &return_to,
            "cli_login",
            None,
        )
        .await;
    }
    if let Err(e) = apply_schema(&state.pool).await {
        tracing::error!(error = %e, "void schema failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "authority unavailable".into(),
        );
    }
    // Expired and consumed rows never accumulate: every insert prunes them,
    // so unauthenticated callers cannot grow this table without bound.
    let now = now_iso();
    let _ = sqlx::query("DELETE FROM void_login WHERE consumed = 1 OR expires_at <= ?")
        .bind(&now)
        .execute(&state.pool)
        .await;
    let pending: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM void_login WHERE approved = 0 AND consumed = 0 AND expires_at > ?",
    )
    .bind(&now)
    .fetch_one(&state.pool)
    .await
    .unwrap_or((0,));
    if pending.0 >= MAX_LOGIN_PENDING {
        return err(
            StatusCode::TOO_MANY_REQUESTS,
            "temporarily_unavailable",
            "too many pending login requests".into(),
        );
    }
    let request_id = format!("vlr_{}", hex32());
    let code = hex32();
    let expires_at = (chrono::Utc::now() + chrono::Duration::seconds(LOGIN_REQUEST_TTL_SECS))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    // The clear code is stored until first reveal so the approval page can
    // complete the redirect; the digest gates the exchange and the row is
    // consumed single-use either way. A leaked code is useless without the
    // CLI's PKCE verifier. The row dies with the TTL; the exchange nulls
    // the clear code the moment it is spent.
    if let Err(e) = sqlx::query(
        "INSERT INTO void_login (request_id, code_digest, revealed_code, cli_state, code_challenge, created_at, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&request_id)
    .bind(digest(&code))
    .bind(&code)
    .bind(&cli_state)
    .bind(&challenge)
    .bind(&now)
    .bind(&expires_at)
    .execute(&state.pool)
    .await
    {
        tracing::error!(error = %e, "void login record failed");
        return err(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable", "authority unavailable".into());
    }
    let origin = super::discovery::api_origin(
        &state.config,
        headers
            .get(axum::http::header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("localhost"),
    );
    // A live passkey session turns the page into one-click consent: the
    // signed-in principal approves as themselves (`POST /auth/login/decision`,
    // session + same-origin gated, `fetch` so the polling page stays alive
    // to deliver the code). Otherwise the page links to sign-in with this
    // login URL as `next`, and always keeps the headless pairing
    // instructions as the break-glass path.
    let login_uri = format!(
        "/auth/login?redirect={}&provider=noite&code_challenge={}&code_challenge_method=S256",
        enc(&redirect),
        enc(&challenge),
    );
    let _ = &login_uri;
    // Where this login returns the code: the CLI's loopback callback, shown
    // so the operator can tell a local login from a link someone sent them.
    // The redirect already passed localhost validation above.
    let callback_host = redirect
        .strip_prefix("http://")
        .and_then(|rest| rest.split(['/', '?']).next())
        .unwrap_or("localhost");
    let created_ms = chrono::Utc::now().timestamp_millis();
    let human_block = match session {
        Some((principal_id, display)) => {
            let preview = consent_preview(&state.pool, &principal_id).await;
            if preview.is_empty() {
                format!(
                    "<p>Signed in as <b>{}</b>: this account holds none of the CLI's scopes, so it cannot approve this login — or use the headless approval below.</p>",
                    html_escape(&display),
                )
            } else {
                let scopes = preview
                    .iter()
                    .map(|s| html_escape(s.as_str()))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "<p>Signed in as <b>{display}</b>.</p>\
                    <p>Approving mints an instance-scoped login grant for this principal with: <code>{scopes}</code> (30-day expiry).</p>\
                    <p><button id=\"approve\">Approve this terminal</button> \
                    <button id=\"deny\">Deny</button></p>\
                    <p id=\"decision\"></p>\
                    <script>\
                    const decide = async (decision) => {{\
                      document.getElementById(\"decision\").textContent = \"\";\
                      const res = await fetch(\"/auth/login/decision\", {{\
                        method: \"POST\",\
                        headers: {{ \"Content-Type\": \"application/x-www-form-urlencoded\" }},\
                        body: \"request_id=\" + encodeURIComponent(id) + \"&decision=\" + encodeURIComponent(decision)\
                      }});\
                      if (!res.ok) {{\
                        document.getElementById(\"decision\").textContent = \"Decision refused — reload and try again.\";\
                        return;\
                      }}\
                      if (decision === \"deny\") {{\
                        document.getElementById(\"status\").textContent = \"Denied — the terminal was not connected.\";\
                      }}\
                    }};\
                    document.getElementById(\"approve\").addEventListener(\"click\", () => decide(\"allow\"));\
                    document.getElementById(\"deny\").addEventListener(\"click\", () => decide(\"deny\"));\
                    </script>",
                    display = html_escape(&display),
                    scopes = scopes,
                )
            }
        }
        None => String::new(),
    };
    // Every interpolated value is escaped for its context: HTML for markup,
    // `\uXXXX` JSON for the script block, so a crafted `redirect` or
    // `challenge` cannot break out (B4). The legacy runner token is not
    // named here on purpose: it is never an approval credential.
    let page = format!(
        r#"<!doctype html><meta charset="utf-8"><title>Sign in to Noite</title>
<h1>Sign in to Noite</h1>
<p>A terminal asked to connect the <code>void</code> CLI as this install's operator.</p>
<p><strong>Approve only if you just ran <code>void login</code> on this computer — never for a link someone sent you.</strong></p>
<p>Request <code>{request_id}</code> · created <span id="age">just now</span> · returns the code to <code>{callback}</code> on this computer.</p>
{human_block}
<p>Approve it on the runner host with an already-paired grant:</p>
<pre>curl -s -X POST "{origin}/auth/cli/approve" -H "Authorization: Bearer &lt;paired-grant&gt;" -H 'Content-Type: application/json' -d '{{"request_id":"{request_id}"}}'</pre>
<p>Or reserve the approval on the runner host (<code>noite-runner admin approve create --principal &lt;you&gt; --scope project:read --scope project:deploy --scope project:preview --scope project:replay --scope project:data:read --scope project:data:write --instance --challenge "{challenge}"</code>), then redeem the printed <code>ap_…</code> code:</p>
<pre>curl -s -X POST "{origin}/auth/cli/approve" -H 'Content-Type: application/json' -d '{{"request_id":"{request_id}","approval_code":"ap_…"}}'</pre>
<p>The login grant belongs to the approving principal, capped to that principal's own scopes and a 30-day expiry; the legacy runner token is never accepted here.</p>
<p id="status">Waiting for approval…</p>
<script>
const id = {request_json};
const born = {created_ms};
const age = () => {{
  const s = Math.max(0, Math.floor((Date.now() - born) / 1000));
  document.getElementById("age").textContent = s < 5 ? "just now" : (s < 60 ? s + "s ago" : Math.floor(s / 60) + "m ago");
}};
const poll = async () => {{
  age();
  const res = await fetch("./cli/status?request_id=" + encodeURIComponent(id));
  if (!res.ok) {{
    document.getElementById("status").textContent = "This request is no longer pending (denied or expired).";
    return;
  }}
  const body = await res.json();
  if (body.approved && body.code) {{
    document.getElementById("status").textContent = "Approved — returning to the terminal…";
    const target = new URL({redirect_json});
    target.searchParams.set("code", body.code);
    window.location = target.toString();
  }} else {{
    setTimeout(poll, 1500);
  }}
}};
poll();
</script>"#,
        human_block = human_block,
        request_id = html_escape(&request_id),
        callback = html_escape(&format!("http://{callback_host}")),
        origin = html_escape(&origin),
        challenge = html_escape(&challenge),
        request_json = json_for_script(&serde_json::Value::String(request_id.clone())),
        redirect_json = json_for_script(&serde_json::Value::String(redirect.clone())),
        created_ms = created_ms,
    );
    (
        StatusCode::OK,
        [
            (
                axum::http::header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; script-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'",
            ),
        ],
        Html(page),
    )
        .into_response()
}

#[derive(Serialize)]
pub(crate) struct LoginStatus {
    approved: bool,
    code: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct StatusQuery {
    request_id: Option<String>,
}

pub async fn login_status_handler(
    State(state): State<AppState>,
    Query(query): Query<StatusQuery>,
) -> impl IntoResponse {
    let Some(request_id) = query.request_id.filter(|r| !r.is_empty()) else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request_id is required".into(),
        );
    };
    let row: Option<(i64, Option<String>, String)> = sqlx::query_as(
        "SELECT approved, revealed_code, expires_at FROM void_login WHERE request_id = ? AND consumed = 0",
    )
    .bind(&request_id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    match row {
        None => err(
            StatusCode::NOT_FOUND,
            "invalid_grant",
            "unknown login request".into(),
        ),
        Some((_, _, expires_at)) if expires_at <= now_iso() => err(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "login request expired".into(),
        ),
        Some((approved, revealed, _)) => (
            StatusCode::OK,
            Json(LoginStatus {
                approved: approved != 0,
                code: if approved != 0 { revealed } else { None },
            }),
        )
            .into_response(),
    }
}
/// The approval decision: the principal, the scopes it holds, its resource
/// shape, the parent grant id (bearer path only), and its expiry.
type Approver = (String, Vec<Scope>, Resource, Option<String>, Option<String>);

#[derive(Deserialize)]
pub(crate) struct ApproveBody {
    request_id: Option<String>,
    /// `ap_…` code from `noite-runner admin approve create … --challenge
    /// <the login page's challenge>`. Alternative to a grant bearer.
    approval_code: Option<String>,
}

/// Local approval by an existing principal — an already-paired grant
/// bearer, or an admin-socket approval code bound to this request's
/// challenge. The login grant belongs to that principal, scopes capped to
/// the approver's own; the audit shows the real actor. The legacy v1
/// runner token is never an approval credential (stack spec §2).
pub async fn login_approve_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ApproveBody>,
) -> impl IntoResponse {
    let Some(request_id) = body.request_id.filter(|r| !r.is_empty()) else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request_id is required".into(),
        );
    };
    if let Err(e) = apply_schema(&state.pool).await {
        tracing::error!(error = %e, "void schema failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "authority unavailable".into(),
        );
    }
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT code_challenge, expires_at FROM void_login WHERE request_id = ? AND consumed = 0 AND approved = 0",
    )
    .bind(&request_id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    let Some((challenge, row_expires)) = row else {
        return err(
            StatusCode::NOT_FOUND,
            "invalid_grant",
            "unknown or already-approved login request".into(),
        );
    };
    if row_expires <= now_iso() {
        let _ = sqlx::query("DELETE FROM void_login WHERE request_id = ?")
            .bind(&request_id)
            .execute(&state.pool)
            .await;
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "login request expired".into(),
        );
    }
    // Approver identity: a human instance-wide grant — never a project CI
    // token, a target grant, or a login grant minted by an earlier
    // `POST /auth/cli/token` (a leaked login grant must not mint its own
    // replacements; approve with the grant that paired the install, or with
    // an approval code) — or an admin-socket approval code bound to this
    // challenge. The legacy v1 runner token is never an approval credential
    // (stack spec §2).
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("")
        .to_string();
    let granted = authority::authenticate(&state.pool, &bearer)
        .await
        .ok()
        .flatten()
        .filter(|access| access.resource == Resource::Instance);
    // A login grant is instance-wide but still not an approver: its label
    // is fixed at mint, so the bearer path checks the granting row. A
    // lookup error fails closed — an unreadable grant never approves.
    let granted = match granted {
        Some(access) => {
            let row = match authority::get_grant(&state.pool, &access.grant_id).await {
                Ok(row) => row,
                Err(e) => {
                    tracing::error!(error = %e, "void login approve grant lookup failed");
                    return err(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "temporarily_unavailable",
                        "authority unavailable".into(),
                    );
                }
            };
            let label = row.map(|meta| meta.label).unwrap_or_default();
            if label == LOGIN_GRANT_LABEL || label == super::operator_core::OPERATOR_SESSION_LABEL {
                audit(
                    &state.pool,
                    &access,
                    "void.login.approve",
                    None,
                    None,
                    "refused",
                )
                .await;
                return err(
                    StatusCode::FORBIDDEN,
                    "forbidden",
                    if label == LOGIN_GRANT_LABEL {
                        "a login grant cannot approve further logins".into()
                    } else {
                        "an operator session cannot approve logins".into()
                    },
                );
            }
            Some(access)
        }
        None => None,
    };
    // … or an admin-socket approval code bound to this challenge. A code
    // reserved for one project is refused before the single-use claim: the
    // peek spends nothing, so the operator can still redeem the code where
    // it belongs.
    let approver: Option<Approver> = match granted {
        Some(access) => Some((
            access.principal_id,
            access.scopes,
            access.resource,
            Some(access.grant_id),
            access.expires_at,
        )),
        None => {
            let Some(code) = body.approval_code.filter(|c| !c.is_empty()) else {
                return err(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "paired grant or admin approval code required".into(),
                );
            };
            // The code's resource rides along from `admin approve create`:
            // a code reserved for one project approves no install-wide
            // login grant. Refuse first — consuming here would burn the
            // single-use code on a request that can never succeed.
            if authority::peek_approval_resource_for_challenge(&state.pool, &code, &challenge)
                .await
                .is_some_and(|resource| resource != Resource::Instance)
            {
                return err(
                    StatusCode::FORBIDDEN,
                    "forbidden",
                    "this approval code is reserved for one project; mint it with --instance to approve a browser login".into(),
                );
            }
            match authority::consume_approval_for_challenge(&state.pool, "", &code, &challenge)
                .await
            {
                Ok((principal_id, scopes, resource)) => {
                    if resource != Resource::Instance {
                        return err(
                            StatusCode::FORBIDDEN,
                            "forbidden",
                            "this approval code is reserved for one project; mint it with --instance to approve a browser login".into(),
                        );
                    }
                    Some((principal_id, scopes, resource, None, None))
                }
                Err(_) => {
                    return err(
                        StatusCode::UNAUTHORIZED,
                        "unauthorized",
                        "unknown, spent, or mismatched approval code".into(),
                    );
                }
            }
        }
    };
    let Some((principal_id, approver_scopes, approver_resource, parent_grant_id, approver_expires)) =
        approver
    else {
        return err(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "paired grant or admin approval code required".into(),
        );
    };
    complete_approval(
        &state.pool,
        &request_id,
        &principal_id,
        &approver_scopes,
        &approver_resource,
        parent_grant_id.as_deref(),
        approver_expires.as_deref(),
    )
    .await
    .into_response()
}
/// Mint the login grant for an approved request: cap scopes to the CLI's
/// needs and the approver's holdings, cap expiry, record the row, audit.
/// Shared by the headless (paired-grant/approval-code) and human
/// (passkey-session consent) paths — only the approver credential differs.
#[allow(clippy::too_many_arguments)]
async fn complete_approval(
    pool: &sqlx::SqlitePool,
    request_id: &str,
    principal_id: &str,
    approver_scopes: &[Scope],
    approver_resource: &Resource,
    parent_grant_id: Option<&str>,
    approver_expires: Option<&str>,
) -> impl IntoResponse {
    // Cap: the login grant carries at most the CLI's needs, and never more
    // than the approver holds.
    let scopes: Vec<Scope> = HUMAN_SCOPES
        .iter()
        .filter(|s| login_scope_held(approver_scopes, approver_resource, **s))
        .copied()
        .collect();
    if scopes.is_empty() {
        // The approver is authenticated but holds none of the CLI's scopes:
        // record whose grant tried to approve what (the runner API records denials the
        // same way).
        audit(
            pool,
            &Access {
                grant_id: parent_grant_id.unwrap_or_default().to_string(),
                principal_id: principal_id.to_string(),
                scopes: approver_scopes.to_vec(),
                resource: approver_resource.clone(),
                expires_at: approver_expires.map(str::to_string),
            },
            "void.login.approve",
            None,
            None,
            "refused",
        )
        .await;
        return err(
            StatusCode::FORBIDDEN,
            "forbidden",
            "approver holds none of the CLI's scopes".into(),
        );
    }
    // Expiry, not just scopes, is capped: the earlier of the approver's own
    // expiry and the install default (B3). Approval codes reserved for a
    // narrower resource never reach this point (refused above).
    let mut grant_expiry = chrono::Utc::now() + chrono::Duration::days(LOGIN_GRANT_TTL_DAYS);
    if let Some(raw) = approver_expires {
        if let Some(approver_exp) = parse_time(raw) {
            if approver_exp < grant_expiry {
                grant_expiry = approver_exp;
            }
        }
    }
    let grant_expires_at = grant_expiry.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let login_resource = Resource::Instance;
    let (resource_type, project_id, target_id) = login_resource.parts();
    let done = sqlx::query(
        "UPDATE void_login SET principal_id = ?, scopes_json = ?, resource_type = ?, project_id = ?, target_id = ?, \
         parent_grant_id = ?, grant_expires_at = ?, approved = 1 \
         WHERE request_id = ? AND consumed = 0 AND approved = 0",
    )
    .bind(principal_id)
    .bind(crate::authority::scopes_json(&scopes))
    .bind(resource_type)
    .bind(project_id)
    .bind(target_id)
    .bind(parent_grant_id)
    .bind(&grant_expires_at)
    .bind(request_id)
    .execute(pool)
    .await;
    match done {
        Ok(hit) if hit.rows_affected() == 1 => {
            audit(
                pool,
                &Access {
                    grant_id: parent_grant_id.unwrap_or_default().to_string(),
                    principal_id: principal_id.to_string(),
                    scopes: scopes.clone(),
                    resource: login_resource.clone(),
                    expires_at: approver_expires.map(str::to_string),
                },
                "void.login.approve",
                None,
                None,
                "ok",
            )
            .await;
            (
                StatusCode::OK,
                Json(serde_json::json!({ "ok": true, "request_id": request_id })),
            )
                .into_response()
        }
        Ok(_) => err(
            StatusCode::NOT_FOUND,
            "invalid_grant",
            "unknown or already-approved login request".into(),
        ),
        Err(e) => {
            tracing::error!(error = %e, "void approve failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            )
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct DecisionBody {
    request_id: Option<String>,
    decision: Option<String>,
}

/// Browser approval by the signed-in principal: the human path. Gated by the
/// live passkey session plus same-origin (the consent `fetch` posts from the
/// API origin, carrying the real `Origin`). The grant, caps, and audit match
/// the headless path exactly — only the approver credential differs (live
/// session instead of paired grant). A refusal deletes the request so the
/// CLI's status poll fails fast instead of hanging to expiry.
pub async fn login_decision_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<DecisionBody>,
) -> impl IntoResponse {
    if !crate::api::farol_auth::same_origin(&state, &headers) {
        return err(
            StatusCode::FORBIDDEN,
            "forbidden",
            "same-origin only".into(),
        );
    }
    let Some((principal_id, _)) = browser_session(&state, &headers).await else {
        return err(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "login required".into(),
        );
    };
    let Some(request_id) = form.request_id.filter(|r| !r.is_empty()) else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "request_id is required".into(),
        );
    };
    let allow = match form.decision.as_deref() {
        Some("allow") => true,
        Some("deny") => false,
        _ => {
            return err(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "decision must be allow or deny".into(),
            );
        }
    };
    if let Err(e) = apply_schema(&state.pool).await {
        tracing::error!(error = %e, "void schema failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "authority unavailable".into(),
        );
    }
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT code_challenge, expires_at, created_at FROM void_login WHERE request_id = ? AND consumed = 0 AND approved = 0",
    )
    .bind(&request_id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    let Some((_challenge, row_expires, row_created)) = row else {
        return err(
            StatusCode::NOT_FOUND,
            "invalid_grant",
            "unknown or already-approved login request".into(),
        );
    };
    if row_expires <= now_iso() {
        let _ = sqlx::query("DELETE FROM void_login WHERE request_id = ?")
            .bind(&request_id)
            .execute(&state.pool)
            .await;
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "login request expired".into(),
        );
    }
    // Freshness bound for the human path (see `DECISION_MAX_AGE_SECS`): a
    // stale request is refused like an expired one and deleted, so a
    // replayed link can never be blessed late. Unparseable timestamps fail
    // closed.
    let fresh = row_created
        .parse::<chrono::DateTime<chrono::Utc>>()
        .map(|t| chrono::Utc::now().signed_duration_since(t).num_seconds() <= DECISION_MAX_AGE_SECS)
        .unwrap_or(false);
    if !fresh {
        let _ = sqlx::query("DELETE FROM void_login WHERE request_id = ?")
            .bind(&request_id)
            .execute(&state.pool)
            .await;
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "login request expired".into(),
        );
    }
    // The approver is the session principal; the held union (standing
    // entitlements plus live bearers) is the holding, filtered to the
    // instance-wide grants a login may rest on.
    let held = match login_held_access(&state.pool, &principal_id).await {
        Ok(held) => held,
        Err(e) => {
            tracing::error!(error = %e, "void decision held access failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
    };
    let approver_scopes: Vec<Scope> = held
        .iter()
        .filter(|a| a.resource == Resource::Instance)
        .flat_map(|a| a.scopes.clone())
        .collect();
    if !allow {
        audit(
            &state.pool,
            &Access {
                grant_id: String::new(),
                principal_id: principal_id.clone(),
                scopes: approver_scopes,
                resource: Resource::Instance,
                expires_at: None,
            },
            "void.login.approve",
            None,
            None,
            "denied",
        )
        .await;
        let _ = sqlx::query("DELETE FROM void_login WHERE request_id = ?")
            .bind(&request_id)
            .execute(&state.pool)
            .await;
        return (
            StatusCode::OK,
            Json(serde_json::json!({ "ok": true, "denied": true })),
        )
            .into_response();
    }
    complete_approval(
        &state.pool,
        &request_id,
        &principal_id,
        &approver_scopes,
        &Resource::Instance,
        None,
        None,
    )
    .await
    .into_response()
}
// Project tokens: human (instance) grants only — a project grant cannot
// mint further credentials.

/// One login row as the token exchange reads it: digests, the stored
/// approver identity, the challenge to match, and the TTL bookkeeping.
type LoginRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
);

#[derive(Deserialize)]
pub(crate) struct TokenBody {
    code: Option<String>,
    state: Option<String>,
    code_verifier: Option<String>,
}

/// `POST /auth/cli/token`: single-use code + PKCE verifier → grant bearer.
pub async fn login_token_handler(
    State(state): State<AppState>,
    Json(body): Json<TokenBody>,
) -> impl IntoResponse {
    let (Some(code), Some(cli_state), Some(verifier)) = (body.code, body.state, body.code_verifier)
    else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "code, state, and code_verifier are required".into(),
        );
    };
    if !is_verifier(&verifier) {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "code, state, and code_verifier are required".into(),
        );
    }
    let expected = pkce_challenge(&verifier);
    let row: Option<LoginRow> = sqlx::query_as(
        "SELECT request_id, code_digest, code_challenge, principal_id, scopes_json, resource_type, project_id, target_id, \
         expires_at, grant_expires_at, parent_grant_id FROM void_login \
         WHERE revealed_code = ? AND cli_state = ? AND consumed = 0",
    )
    .bind(&code)
    .bind(&cli_state)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    let Some((
        request_id,
        code_digest,
        challenge,
        principal_id,
        scopes_json,
        resource_type,
        project_id,
        target_id,
        row_expires,
        grant_expires_at,
        _parent_grant_id,
    )) = row
    else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "invalid or expired code".into(),
        );
    };
    if digest(&code) != code_digest || expected != challenge {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "invalid or expired code".into(),
        );
    }
    // The approval stored the real principal; the token handler only mints
    // for it — never for a shared identity. The request TTL is enforced
    // here too: an approved-but-unredeemed row still dies on schedule.
    if row_expires <= now_iso() {
        let _ = sqlx::query("DELETE FROM void_login WHERE revealed_code = ?")
            .bind(&code)
            .execute(&state.pool)
            .await;
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "login request expired".into(),
        );
    }
    let (Some(principal_id), Some(scopes_json), Some(resource_type)) =
        (principal_id, scopes_json, resource_type)
    else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "login was never approved".into(),
        );
    };
    let Some(resource) = Resource::read(&resource_type, project_id, target_id) else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "login approval is malformed".into(),
        );
    };
    // The approval fixed the grant's expiry; a row from before the TTL
    // columns backfills to the install default.
    let grant_expires_at = grant_expires_at
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            (chrono::Utc::now() + chrono::Duration::days(LOGIN_GRANT_TTL_DAYS))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        });
    let scopes = crate::authority::parse_scopes(&scopes_json);
    // Single-use: consume before minting so a retry cannot double-issue.
    let consumed =
        sqlx::query("UPDATE void_login SET consumed = 1 WHERE revealed_code = ? AND consumed = 0")
            .bind(&code)
            .execute(&state.pool)
            .await;
    if !matches!(consumed, Ok(hit) if hit.rows_affected() == 1) {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "invalid or expired code".into(),
        );
    }
    // The clear code has served its purpose: it never rests in the database
    // or its snapshots past the exchange. Blanked by `request_id` — the
    // row's stable key — not by `cli_state`, which the CLI parks per
    // callback and could theoretically share across requests.
    let _ = sqlx::query("UPDATE void_login SET revealed_code = '' WHERE request_id = ?")
        .bind(&request_id)
        .execute(&state.pool)
        .await;
    let grant = authority::NewGrant {
        principal_id: principal_id.clone(),
        label: LOGIN_GRANT_LABEL.to_string(),
        scopes: scopes.clone(),
        resource: resource.clone(),
        expires_at: Some(grant_expires_at),
    };
    match authority::create_grant_with_origin(&state.pool, &grant, "cli_login").await {
        Ok((meta, token)) => {
            state.state_sync.mark_dirty();
            audit(
                &state.pool,
                &Access {
                    grant_id: meta.id.clone(),
                    principal_id: principal_id.clone(),
                    scopes: scopes.clone(),
                    resource,
                    expires_at: meta.expires_at.clone(),
                },
                "void.login.mint",
                None,
                None,
                "ok",
            )
            .await;
            (StatusCode::OK, Json(serde_json::json!({ "token": token }))).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "void grant mint failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            )
        }
    }
}

pub async fn whoami_handler(Extension(access): Extension<Access>) -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(
            serde_json::json!({ "id": access.principal_id, "login": "operator", "plan": "noite" }),
        ),
    )
}

#[allow(clippy::result_large_err)] // Response is the natural error type for these handlers.
/// Project tokens: human (instance) grants only — a project grant cannot
/// mint further credentials. Every handler below also checks deploy scope
/// (create/renew) or ownership (revoke/renew) on top of this gate.
fn require_instance(access: &Access) -> Result<(), axum::response::Response> {
    if access.resource == Resource::Instance {
        Ok(())
    } else {
        Err(err(
            StatusCode::FORBIDDEN,
            "forbidden",
            "project tokens need a human login grant".into(),
        ))
    }
}

/// Whether the caller may administer project tokens: the grant's own
/// principal, or an instance admin.
pub(crate) fn may_administer(access: &Access, target: &authority::GrantMeta) -> bool {
    target.principal_id == access.principal_id
        || (access.scopes.contains(&Scope::InstanceAdmin) && access.resource == Resource::Instance)
}

/// The project-token scopes a caller can delegate: the fixed CI token set
/// intersected with the caller's own scopes (an instance admin holds the
/// wildcard and delegates the whole set).
pub(crate) fn project_token_scopes_for(access: &Access) -> Vec<Scope> {
    if access.scopes.contains(&Scope::InstanceAdmin) {
        PROJECT_TOKEN_SCOPES.to_vec()
    } else {
        PROJECT_TOKEN_SCOPES
            .iter()
            .filter(|scope| access.scopes.contains(scope))
            .copied()
            .collect()
    }
}

/// Expiry for one minted project token, capped by the principal's standing
/// holdings (entitlements and non-expiring grants) rather than the short
/// OAuth access bearer that made the call. The caller's own expiry is only
/// the fail-closed fallback when the principal has no standing holding for
/// this project.
pub(crate) async fn project_token_expiry(
    state: &AppState,
    access: &Access,
    project_id: &str,
    expires_in_days: Option<i64>,
) -> Result<String, sqlx::Error> {
    let standing = authority::held_refresh_access(&state.pool, &access.principal_id).await?;
    let mut saw = false;
    let mut unbounded = false;
    let mut earliest: Option<String> = None;
    for holding in standing {
        if !holding.allows(Scope::ProjectDeploy, Some(project_id), None) {
            continue;
        }
        saw = true;
        match holding.expires_at {
            Some(exp) => {
                earliest = Some(match earliest {
                    Some(current) if current <= exp => current,
                    _ => exp,
                });
            }
            None => unbounded = true,
        }
    }
    let cap = if saw {
        if unbounded {
            None
        } else {
            earliest
        }
    } else {
        access.expires_at.clone()
    };
    Ok(capped_expiry(expires_in_days, cap.as_deref()))
}

/// The shared mint behind the Void `void project token create` route and the
/// `/api/v1` project-token route: one project-scoped bearer grant, capped by
/// the principal's standing holdings, handed back exactly once. The row is
/// marked as a project token in the same transaction so listings return only
/// minted tokens.
pub(crate) async fn mint_project_token_grant(
    state: &AppState,
    access: &Access,
    project_id: &str,
    name: Option<String>,
    expires_in_days: Option<i64>,
) -> Result<(authority::GrantMeta, String), sqlx::Error> {
    let expires_at = project_token_expiry(state, access, project_id, expires_in_days).await?;
    let grant = authority::NewGrant {
        principal_id: access.principal_id.clone(),
        label: name.unwrap_or_else(|| "void cli".to_string()),
        scopes: project_token_scopes_for(access),
        resource: Resource::Project {
            project_id: project_id.to_string(),
        },
        expires_at: Some(expires_at),
    };
    let mut tx = authority::begin_immediate(&state.pool).await?;
    let (meta, bearer) =
        authority::create_grant_with_origin(&mut *tx, &grant, "project_token").await?;
    authority::mark_project_token(&mut tx, &meta.id).await?;
    tx.commit().await?;
    Ok((meta, bearer))
}

/// Refusal audit: denied token operations are recorded, like the runner API's
/// `require_mutation` refusals.
async fn audit_refused(pool: &sqlx::SqlitePool, access: &Access, action: &str, project_id: &str) {
    audit(pool, access, action, Some(project_id), None, "refused").await;
}

#[derive(Deserialize)]
pub(crate) struct CreateTokenBody {
    name: Option<String>,
    #[serde(rename = "expiresInDays")]
    expires_in_days: Option<i64>,
}

pub async fn create_token_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Json(body): Json<CreateTokenBody>,
) -> impl IntoResponse {
    if let Err(res) = require_instance(&access) {
        return res;
    }
    if id.trim().is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "project id is required".into(),
        );
    }
    // The token names the canonical project id however the caller
    // addressed it (id or slug), so later checks compare one form.
    let app = match app_or_404(&state.pool, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let (project_id, resource) = (
        app.id.clone(),
        Resource::Project {
            project_id: app.id.clone(),
        },
    );
    if !access.allows(Scope::ProjectDeploy, Some(&project_id), None) {
        audit_refused(&state.pool, &access, "void.token.create", &project_id).await;
        return err(
            StatusCode::FORBIDDEN,
            "forbidden",
            "grant does not allow this operation".into(),
        );
    }
    let _ = resource;
    match mint_project_token_grant(
        &state,
        &access,
        &project_id,
        body.name,
        body.expires_in_days,
    )
    .await
    {
        Ok((meta, token)) => {
            state.state_sync.mark_dirty();
            audit(
                &state.pool,
                &access,
                "void.token.create",
                Some(&project_id),
                Some(&meta.id),
                "ok",
            )
            .await;
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "id": meta.id,
                    "token": token,
                    "expiresAt": meta.expires_at,
                })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "void project token mint failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            )
        }
    }
}

pub async fn list_tokens_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(res) = require_instance(&access) {
        return res;
    }
    let app = match app_or_404(&state.pool, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let project_id = app.id.clone();
    let token_ids = match authority::project_token_ids(&state.pool, &access.principal_id).await {
        Ok(ids) => ids,
        Err(e) => {
            tracing::error!(error = %e, "void token list markers failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
    };
    match authority::list_grants(&state.pool, Some(&access.principal_id)).await {
        Ok(grants) => {
            // Revoked and expired rows are listed with their real state:
            // nothing revoked reads as live. Only tokens minted through the
            // project-token route are listed, never every bearer.
            let rows: Vec<Value> = grants
                .into_iter()
                .filter(|g| {
                    token_ids.contains(&g.id)
                        && g.resource
                            == Resource::Project {
                                project_id: project_id.clone(),
                            }
                })
                .map(|g| {
                    serde_json::json!({
                        "id": g.id,
                        "name": g.label,
                        "createdAt": g.created_at,
                        "expiresAt": g.expires_at,
                        "revokedAt": g.revoked_at,
                    })
                })
                .collect();
            (StatusCode::OK, Json(rows)).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "void token list failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            )
        }
    }
}

pub async fn revoke_token_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, credential_id)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Err(res) = require_instance(&access) {
        return res;
    }
    let app = match app_or_404(&state.pool, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let project_id = app.id.clone();
    // A read-only grant revokes nothing: revoking a credential is a
    // deploy-shaped mutation on the project (B1).
    if !access.allows(Scope::ProjectDeploy, Some(&project_id), None) {
        audit_refused(&state.pool, &access, "void.token.revoke", &project_id).await;
        return err(
            StatusCode::FORBIDDEN,
            "forbidden",
            "grant does not allow this operation".into(),
        );
    }
    let target = match authority::get_grant(&state.pool, credential_id.trim()).await {
        Ok(target) => target,
        Err(e) => {
            tracing::error!(error = %e, "void token revoke lookup failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
    };
    // The credential id can never address another principal's grant, the
    // admin grant, another project's token, or a non-token bearer (OAuth /
    // login). Unknown and already-revoked ids read as not found either way.
    let is_token = match authority::is_project_token(&state.pool, credential_id.trim()).await {
        Ok(value) => value,
        Err(e) => {
            tracing::error!(error = %e, "void token revoke marker lookup failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
    };
    let owned = is_token
        && target.as_ref().is_some_and(|t| {
            t.resource
                == Resource::Project {
                    project_id: project_id.clone(),
                }
                && t.revoked_at.is_none()
                && may_administer(&access, t)
        });
    if !owned {
        audit_refused(&state.pool, &access, "void.token.revoke", &project_id).await;
        return err(
            StatusCode::NOT_FOUND,
            "not_found",
            "credential not found".into(),
        );
    }
    // Same writer fence as every other state mutation in this process, then
    // a managed `BEGIN IMMEDIATE`: the revoke and its audit row commit
    // together (farol_pairing's revoke shape).
    let _guard = authority::ADMIN_MUTATE.lock().await;
    let mut tx = match authority::begin_immediate(&state.pool).await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(error = %e, "void token revoke could not open writer");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
    };
    let revoked = authority::revoke_grant(&mut *tx, credential_id.trim())
        .await
        .unwrap_or(false);
    if revoked {
        let entry = authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "void.token.revoke".to_string(),
            project_id: Some(project_id.clone()),
            target_id: Some(credential_id.trim().to_string()),
            sha: None,
            scopes: access.scopes.clone(),
            outcome: "ok".to_string(),
        };
        if authority::write_audit(&mut *tx, &entry).await.is_err() {
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
    }
    match tx.commit().await {
        Ok(()) if revoked => {
            state.state_sync.mark_dirty();
            (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response()
        }
        Ok(()) => err(
            StatusCode::NOT_FOUND,
            "not_found",
            "credential not found".into(),
        ),
        Err(e) => {
            tracing::error!(error = %e, "void token revoke commit failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            )
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct RenewBody {
    #[serde(rename = "expiresInDays")]
    expires_in_days: Option<i64>,
}

/// Renew = revoke + reissue under the same label (the authority keeps no
/// expiry rewrite; a fresh bearer is the honest rotation).
pub async fn renew_token_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path((id, credential_id)): Path<(String, String)>,
    Json(body): Json<RenewBody>,
) -> impl IntoResponse {
    if let Err(res) = require_instance(&access) {
        return res;
    }
    let app = match app_or_404(&state.pool, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let (project_id, resource) = (
        app.id.clone(),
        Resource::Project {
            project_id: app.id.clone(),
        },
    );
    if !access.allows(Scope::ProjectDeploy, Some(&project_id), None) {
        audit_refused(&state.pool, &access, "void.token.renew", &project_id).await;
        return err(
            StatusCode::FORBIDDEN,
            "forbidden",
            "grant does not allow this operation".into(),
        );
    }
    let target = match authority::get_grant(&state.pool, credential_id.trim()).await {
        Ok(target) => target,
        Err(e) => {
            tracing::error!(error = %e, "void token renew lookup failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
    };
    let is_token = match authority::is_project_token(&state.pool, credential_id.trim()).await {
        Ok(value) => value,
        Err(e) => {
            tracing::error!(error = %e, "void token renew marker lookup failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
    };
    let owned = is_token
        && target.as_ref().is_some_and(|t| {
            t.resource
                == Resource::Project {
                    project_id: project_id.clone(),
                }
                && t.revoked_at.is_none()
                && may_administer(&access, t)
        });
    if !owned {
        audit_refused(&state.pool, &access, "void.token.renew", &project_id).await;
        return err(
            StatusCode::NOT_FOUND,
            "not_found",
            "credential not found".into(),
        );
    }
    let label = target
        .map(|t| t.label)
        .unwrap_or_else(|| "void cli".to_string());
    let scopes: Vec<Scope> = if access.scopes.contains(&Scope::InstanceAdmin) {
        PROJECT_TOKEN_SCOPES.to_vec()
    } else {
        PROJECT_TOKEN_SCOPES
            .iter()
            .filter(|s| access.scopes.contains(s))
            .copied()
            .collect()
    };
    let expiry =
        match project_token_expiry(&state, &access, &project_id, body.expires_in_days).await {
            Ok(value) => value,
            Err(e) => {
                tracing::error!(error = %e, "void token renew expiry failed");
                return err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "temporarily_unavailable",
                    "authority unavailable".into(),
                );
            }
        };
    let _guard = authority::ADMIN_MUTATE.lock().await;
    let mut tx = match authority::begin_immediate(&state.pool).await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(error = %e, "void token renew could not open writer");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
    };
    let _ = authority::revoke_grant(&mut *tx, credential_id.trim()).await;
    let grant = authority::NewGrant {
        principal_id: access.principal_id.clone(),
        label,
        scopes,
        resource,
        expires_at: Some(expiry),
    };
    let minted = authority::create_grant_with_origin(&mut *tx, &grant, "project_token").await;
    let (meta, token) = match minted {
        Ok(ok) => ok,
        Err(e) => {
            tracing::error!(error = %e, "void token renew failed");
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            );
        }
    };
    if let Err(e) = authority::mark_project_token(&mut tx, &meta.id).await {
        tracing::error!(error = %e, "void token renew marker failed");
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "authority unavailable".into(),
        );
    }
    let entry = authority::AuditEntry {
        actor_id: access.principal_id.clone(),
        grant_id: access.grant_id.clone(),
        action: "void.token.renew".to_string(),
        project_id: Some(project_id.clone()),
        target_id: Some(credential_id.trim().to_string()),
        sha: None,
        scopes: access.scopes.clone(),
        outcome: "ok".to_string(),
    };
    if authority::write_audit(&mut *tx, &entry).await.is_err() {
        return err(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "authority unavailable".into(),
        );
    }
    match tx.commit().await {
        Ok(()) => {
            state.state_sync.mark_dirty();
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "id": meta.id,
                    "token": token,
                    "expiresAt": meta.expires_at,
                })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "void token renew commit failed");
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "authority unavailable".into(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_state_parses_localhost_only() {
        assert_eq!(
            localhost_callback_state("http://localhost:51237/callback?state=abc123"),
            Some("abc123".to_string())
        );
        assert_eq!(
            localhost_callback_state("http://127.0.0.1:9/callback?state=s&x=1"),
            Some("s".to_string())
        );
        assert_eq!(
            localhost_callback_state("http://[::1]:9/callback?state=s"),
            Some("s".to_string())
        );
        assert!(localhost_callback_state("http://localhost:9/callback").is_none());
        assert!(localhost_callback_state("http://example.com/callback?state=s").is_none());
        assert!(localhost_callback_state("https://localhost:9/callback?state=s").is_none());
        assert!(localhost_callback_state("http://api.localhost:9/callback?state=s").is_none());
        // Loopback-check bypass: userinfo smuggles an external host past a
        // naive host split, and backslashes slip past URL parsers.
        assert!(localhost_callback_state("http://localhost:1@evil.com/callback?state=s").is_none());
        assert!(localhost_callback_state("http://127.0.0.1@evil.com/callback?state=s").is_none());
        assert!(localhost_callback_state("http://localhost\\@evil.com/callback?state=s").is_none());
        assert!(localhost_callback_state("http://localhost:9/callback?state=s\\evil").is_none());
        assert!(localhost_callback_state("http://localhost.evil.com/callback?state=s").is_none());
    }

    #[test]
    fn approval_page_values_are_escaped() {
        let xss = "<img src=x onerror=alert(1)>";
        let escaped = html_escape(xss);
        assert!(
            !escaped.contains('<') && !escaped.contains('>'),
            "{escaped}"
        );
        assert!(escaped.contains("&lt;img"), "{escaped}");
        let script = serde_json::json!({ "redirect": "http://localhost:9/cb?state=x</script><script>alert(1)</script>" });
        let embedded = json_for_script(&script);
        assert!(!embedded.contains("</script>"), "{embedded}");
        // Still the same JSON string once parsed.
        let reparsed: serde_json::Value = serde_json::from_str(&embedded).expect("valid json");
        assert_eq!(reparsed, script);
    }

    #[test]
    fn minted_expiry_is_clamped_and_capped_to_caller() {
        // Absurd requests clamp to the sane range, never panic.
        let far = parse_time(&capped_expiry(Some(99999), None)).expect("parses");
        let now = chrono::Utc::now();
        assert!(far > now + chrono::Duration::days(364));
        assert!(far < now + chrono::Duration::days(367));
        // A minted token never outlives the grant that minted it.
        assert_eq!(
            capped_expiry(Some(365), Some("2000-01-01T00:00:00.000Z")),
            "2000-01-01T00:00:00.000Z"
        );
    }

    #[test]
    fn pkce_challenge_is_rfc7636() {
        // RFC 7636 appendix B vector.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn verifier_charset_matches_cli() {
        assert!(is_verifier("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"));
        assert!(!is_verifier("short"));
    }

    #[test]
    fn token_bodies_reject_blank_fields() {
        assert!(localhost_callback_state("http://localhost/callback?state=").is_none());
    }

    async fn void_test_state() -> AppState {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        sqlx::raw_sql(include_str!("../../../schema.sql"))
            .execute(&pool)
            .await
            .expect("base schema");
        apply_schema(&pool).await.expect("void schema");
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = std::env::temp_dir()
            .join(format!("void-auth-test-{}", crate::models::new_id()))
            .to_string_lossy()
            .into_owned();
        let (tip_tx, _tip_rx) = crate::host::tips::channel();
        let (log_notify, _log_rx) = tokio::sync::watch::channel(0u64);
        AppState {
            pool,
            config: std::sync::Arc::new(cfg),
            procs: crate::host::supervisor::new_procs(),
            logs: crate::host::logs::new_state(),
            deploying: crate::host::deploy::new_deploying(),
            log_notify,
            wal: crate::host::git_store::build_wal(&crate::config::config_for_tests()),
            tip_tx,
            ready: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            isolation: std::sync::Arc::new(tokio::sync::RwLock::new(
                crate::host::isolation::IsolationStatus::default(),
            )),
            state_sync: crate::host::state::StateSync::new(),
            dns: std::sync::Arc::new(crate::dns::FakeResolver::default()),
            bucket_ok: std::sync::Arc::new(tokio::sync::RwLock::new((
                true,
                String::new(),
                std::time::Instant::now(),
            ))),
            started_at: chrono::Utc::now(),
            source_maps: Default::default(),
        }
    }

    async fn mint_access(
        state: &AppState,
        principal: &str,
        scopes: Vec<Scope>,
        resource: Resource,
    ) -> (Access, String) {
        sqlx::query("INSERT OR IGNORE INTO principal (id, created_at) VALUES (?, ?)")
            .bind(principal)
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .expect("principal");
        let (meta, bearer) = authority::create_grant(
            &state.pool,
            &authority::NewGrant {
                principal_id: principal.to_string(),
                label: "test".to_string(),
                scopes: scopes.clone(),
                resource: resource.clone(),
                expires_at: None,
            },
        )
        .await
        .expect("mint grant");
        (
            Access {
                grant_id: meta.id,
                principal_id: principal.to_string(),
                scopes,
                resource,
                expires_at: None,
            },
            bearer,
        )
    }

    fn future_iso() -> String {
        chrono::Utc::now()
            .checked_add_signed(chrono::Duration::seconds(600))
            .expect("future")
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn past_iso() -> String {
        chrono::Utc::now()
            .checked_sub_signed(chrono::Duration::seconds(600))
            .expect("past")
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    async fn insert_app(state: &AppState) {
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('app_1', 'void-test', 't', 'void-test', 'g', 'b', ?, ?)",
        )
        .bind(now_iso())
        .bind(now_iso())
        .execute(&state.pool)
        .await
        .expect("app row");
    }

    // Router-level regression tests: every test below drives
    // `public_router()` + `router()` with `grant_middleware`, the way the
    // stock CLI does — handler-level tests skip the middleware and prove
    // nothing about the real auth shape.
    use axum::body::Body;
    use axum::http::Request;
    use base64::Engine as _;
    use tower::ServiceExt;

    fn router_app(state: &AppState) -> axum::Router {
        super::super::public_router()
            .merge(super::super::router(state))
            .with_state(state.clone())
    }

    async fn roundtrip(
        app: axum::Router,
        req: Request<Body>,
    ) -> (StatusCode, serde_json::Value, String) {
        let res = app.oneshot(req).await.expect("oneshot");
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 8 * 1024 * 1024)
            .await
            .expect("body");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json, text)
    }

    fn pct(s: &str) -> String {
        let mut out = String::new();
        for b in s.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }

    /// `GET` with an optional bearer and an optional client IP. The IP rides
    /// `X-Noite-Client-Ip` — the header Caddy sets — and the peer defaults
    /// to Caddy itself (loopback), the way production reaches the runner.
    /// Oneshot requests without an inserted peer carry no address, so the
    /// limiter keys by the header — and every test uses its own IP, so the
    /// shared per-IP limiter never leaks budget between tests.
    /// `X-Forwarded-For` and `CF-Connecting-IP` are deliberately never sent
    /// here: the runner ignores both, so tests asserting that must set them
    /// explicitly (see the flood tests below).
    fn get(uri: String, token: Option<&str>, ip: Option<&str>) -> Request<Body> {
        get_with_peer(uri, token, ip, Some("127.0.0.1:4123"))
    }

    /// [`get`], with an explicit peer address (`None` = no `ConnectInfo`
    /// extension, like a bare `oneshot` without a serving stack).
    fn get_with_peer(
        uri: String,
        token: Option<&str>,
        ip: Option<&str>,
        peer: Option<&str>,
    ) -> Request<Body> {
        let mut builder = Request::builder().method("GET").uri(uri);
        if let Some(t) = token {
            builder = builder.header("authorization", format!("Bearer {t}"));
        }
        if let Some(ip) = ip {
            builder = builder.header("x-noite-client-ip", ip);
        }
        let mut req = builder.body(Body::empty()).expect("request");
        if let Some(peer) = peer {
            let addr: std::net::SocketAddr = peer.parse().expect("peer address");
            req.extensions_mut().insert(ConnectInfo(addr));
        }
        req
    }

    fn post(uri: &str, token: Option<&str>, body: serde_json::Value) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(t) = token {
            builder = builder.header("authorization", format!("Bearer {t}"));
        }
        builder.body(Body::from(body.to_string())).expect("request")
    }

    fn put(uri: &str, token: Option<&str>, body: serde_json::Value) -> Request<Body> {
        let mut builder = Request::builder()
            .method("PUT")
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(t) = token {
            builder = builder.header("authorization", format!("Bearer {t}"));
        }
        builder.body(Body::from(body.to_string())).expect("request")
    }

    fn delete(uri: String, token: &str) -> Request<Body> {
        Request::builder()
            .method("DELETE")
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .expect("request")
    }

    fn put_bytes(uri: String, bytes: Vec<u8>) -> Request<Body> {
        Request::builder()
            .method("PUT")
            .uri(uri)
            .header("content-type", "application/octet-stream")
            .body(Body::from(bytes))
            .expect("request")
    }

    /// One browser-login attempt's client-side values: the PKCE pair, the
    /// callback state, and the login page URI carrying them.
    fn login_uri_parts() -> (String, String, String, String) {
        let verifier: String =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let challenge = pkce_challenge(&verifier);
        let cli_state = hex32();
        let redirect = format!("http://localhost:9/callback?state={cli_state}");
        let uri = format!(
            "/auth/login?redirect={}&provider=noite&code_challenge={}&code_challenge_method=S256",
            pct(&redirect),
            challenge,
        );
        (verifier, challenge, cli_state, uri)
    }

    /// A signed-in operator session for tests that render the approval
    /// page (the page now requires Noite ID hand-off when signed out).
    async fn test_login_cookie(state: &AppState) -> String {
        sqlx::query(
            "INSERT OR IGNORE INTO principal (id, kind, created_at) VALUES ('login-tests', 'operator', ?)",
        )
        .bind(now_iso())
        .execute(&state.pool)
        .await
        .expect("principal");
        crate::authority::operator::link_test_identity(&state.pool, "login-tests").await;
        let (_sid, token) = crate::authority::create_session(
            &state.pool,
            "login-tests",
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        .expect("session");
        format!("__Host-noite_session={token}")
    }

    /// Open a login request through the router: (request id, verifier,
    /// callback state, challenge).
    async fn open_login(state: &AppState, xff: &str) -> (String, String, String, String) {
        let (verifier, challenge, cli_state, uri) = login_uri_parts();
        let cookie = test_login_cookie(state).await;
        let mut req = get(uri, None, Some(xff));
        req.headers_mut().insert(
            "cookie",
            axum::http::HeaderValue::from_str(&cookie).unwrap(),
        );
        let (status, _, page) = roundtrip(router_app(state), req).await;
        assert_eq!(status, StatusCode::OK);
        let marker = "Request <code>";
        let start = page.find(marker).expect("request id") + marker.len();
        let end = page[start..].find("</code>").expect("request id end") + start;
        (page[start..end].to_string(), verifier, cli_state, challenge)
    }

    /// Open a login request as a signed-in browser: (request id, verifier,
    /// callback state, challenge, page HTML).
    async fn open_login_as(
        state: &AppState,
        xff: &str,
        cookie: Option<&str>,
    ) -> (String, String, String, String, String) {
        let (verifier, challenge, cli_state, uri) = login_uri_parts();
        let mut builder = Request::builder().method("GET").uri(uri);
        if let Some(c) = cookie {
            builder = builder.header("cookie", c);
        }
        if !xff.is_empty() {
            builder = builder.header("x-noite-client-ip", xff);
        }
        let mut req = builder.body(Body::empty()).expect("request");
        req.extensions_mut().insert(ConnectInfo(
            "127.0.0.1:4123"
                .parse::<std::net::SocketAddr>()
                .expect("peer address"),
        ));
        let (status, _, page) = roundtrip(router_app(state), req).await;
        assert_eq!(status, StatusCode::OK);
        let marker = "Request <code>";
        let start = page.find(marker).expect("request id") + marker.len();
        let end = page[start..].find("</code>").expect("request id end") + start;
        (
            page[start..end].to_string(),
            verifier,
            cli_state,
            challenge,
            page,
        )
    }

    /// A signed-in browser: instance grant with the CLI scopes plus a live
    /// passkey session. Returns the `Cookie` header value.
    async fn mint_session(state: &AppState, principal: &str) -> String {
        let _ = mint_access(state, principal, HUMAN_SCOPES.to_vec(), Resource::Instance).await;
        crate::authority::operator::link_test_identity(&state.pool, principal).await;
        let (_sid, token) = crate::authority::create_session(
            &state.pool,
            principal,
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        .expect("session");
        format!("{}={token}", crate::authority::SESSION_COOKIE)
    }

    /// A signed-in browser with no holdings: the consent page must refuse
    /// to offer approval.
    async fn mint_bare_session(state: &AppState, principal: &str) -> String {
        sqlx::query("INSERT OR IGNORE INTO principal (id, created_at) VALUES (?, ?)")
            .bind(principal)
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .expect("principal");
        crate::authority::operator::link_test_identity(&state.pool, principal).await;
        let (_sid, token) = crate::authority::create_session(
            &state.pool,
            principal,
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        .expect("session");
        format!("{}={token}", crate::authority::SESSION_COOKIE)
    }

    /// `POST` a urlencoded browser form with an optional session cookie and
    /// optional `Origin` (the consent `fetch` sends the real one; forgery
    /// tests omit or falsify it).
    fn post_form(
        uri: &str,
        cookie: Option<&str>,
        origin: Option<&str>,
        body: String,
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/x-www-form-urlencoded");
        if let Some(c) = cookie {
            builder = builder.header("cookie", c);
        }
        if let Some(o) = origin {
            builder = builder.header("origin", o);
        }
        builder.body(Body::from(body)).expect("request")
    }

    async fn insert_void_marker(state: &AppState, app_id: &str) {
        sqlx::query("INSERT OR IGNORE INTO void_project (app_id, created_at) VALUES (?, ?)")
            .bind(app_id)
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .expect("void marker");
    }

    /// A read-only instance grant cannot mint project tokens (B1).
    #[tokio::test]
    async fn read_only_grant_cannot_mint() {
        let state = void_test_state().await;
        insert_app(&state).await;
        let (_, bearer) = mint_access(
            &state,
            "tester",
            vec![Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/projects/app_1/tokens",
                Some(&bearer),
                serde_json::json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// A read-only instance grant cannot revoke another principal's token
    /// through the real router: the credential reads as not found and stays
    /// live (B1).
    #[tokio::test]
    async fn read_only_grant_cannot_revoke() {
        let state = void_test_state().await;
        insert_app(&state).await;
        let (victim, _) = mint_access(
            &state,
            "victim",
            PROJECT_TOKEN_SCOPES.to_vec(),
            Resource::Project {
                project_id: "app_1".to_string(),
            },
        )
        .await;
        let (_, attacker_bearer) = mint_access(
            &state,
            "attacker",
            vec![Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let (status, _, _) = roundtrip(
            router_app(&state),
            delete(
                format!("/projects/app_1/tokens/{}", victim.grant_id),
                &attacker_bearer,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let live = authority::get_grant(&state.pool, &victim.grant_id)
            .await
            .expect("lookup")
            .expect("victim grant");
        assert!(live.revoked_at.is_none(), "victim grant stays live");
    }

    /// A project CI token cannot approve a login through the real router:
    /// only human instance-wide grants can. An instance grant approves
    /// fine (B3).
    #[tokio::test]
    async fn project_token_cannot_approve_login() {
        let state = void_test_state().await;
        let (request_id, _, _, _) = open_login(&state, "10.240.1.1").await;
        let (_, project_bearer) = mint_access(
            &state,
            "ci-bot",
            PROJECT_TOKEN_SCOPES.to_vec(),
            Resource::Project {
                project_id: "app_1".to_string(),
            },
        )
        .await;
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/auth/cli/approve",
                Some(&project_bearer),
                serde_json::json!({ "request_id": request_id }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Control: a human instance grant with the CLI scopes approves.
        let (_, human_bearer) =
            mint_access(&state, "tester", HUMAN_SCOPES.to_vec(), Resource::Instance).await;
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/auth/cli/approve",
                Some(&human_bearer),
                serde_json::json!({ "request_id": request_id }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    /// The human path through the real router: a live passkey session on the
    /// approval page offers one-click consent, and the minted login grant
    /// completes the CLI exchange exactly like a headless approval.
    #[tokio::test]
    async fn session_consent_approves_login() {
        let state = void_test_state().await;
        let cookie = mint_session(&state, "op").await;
        let origin = state.config.public_api_origin();
        // The page offers consent to the signed-in principal…
        let (request_id, verifier, cli_state, _, page) =
            open_login_as(&state, "10.240.3.1", Some(&cookie)).await;
        assert!(page.contains("Approve this terminal"), "consent offered");
        assert!(page.contains("project:read"), "scopes previewed");
        // …while a signed-out browser is redirected to Noite ID's operator
        // hand-off for the same login URL (no approval page rendered).
        let (_, _, _, uri) = login_uri_parts();
        let res = router_app(&state)
            .oneshot(get(uri, None, Some("10.240.3.1")))
            .await
            .expect("login redirect");
        assert_eq!(res.status(), StatusCode::FOUND);
        let loc = res
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(
            loc.starts_with("http://id.localhost:9080/operator/authorize?"),
            "{loc}"
        );
        assert!(loc.contains("return_to="), "{loc}");
        // Consent through the `fetch` endpoint mints the login grant.
        let (status, _, _) = roundtrip(
            router_app(&state),
            post_form(
                "/auth/login/decision",
                Some(&cookie),
                Some(&origin),
                format!("request_id={request_id}&decision=allow"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, json, _) = roundtrip(
            router_app(&state),
            get(
                format!("/auth/cli/status?request_id={request_id}"),
                None,
                Some("10.240.3.1"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["approved"], serde_json::Value::Bool(true));
        let code = json["code"].as_str().expect("code").to_string();
        let (status, json, _) = roundtrip(
            router_app(&state),
            post(
                "/auth/cli/token",
                None,
                serde_json::json!({ "code": code, "state": cli_state, "code_verifier": verifier }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(json["token"].as_str().expect("token").starts_with("nt_"));
    }

    /// Session consent without a session is refused: the human path never
    /// degrades to an anonymous approval.
    #[tokio::test]
    async fn session_consent_needs_session() {
        let state = void_test_state().await;
        let (request_id, _, _, _) = open_login(&state, "10.240.3.2").await;
        let origin = state.config.public_api_origin();
        let (status, _, _) = roundtrip(
            router_app(&state),
            post_form(
                "/auth/login/decision",
                None,
                Some(&origin),
                format!("request_id={request_id}&decision=allow"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// Session consent without the real `Origin` is refused: a cross-origin
    /// form cannot ride the cookie.
    #[tokio::test]
    async fn session_consent_needs_same_origin() {
        let state = void_test_state().await;
        let cookie = mint_session(&state, "op").await;
        let (request_id, _, _, _) = open_login(&state, "10.240.3.3").await;
        for origin in [None, Some("https://evil.example".to_string())] {
            let (status, _, _) = roundtrip(
                router_app(&state),
                post_form(
                    "/auth/login/decision",
                    Some(&cookie),
                    origin.as_deref(),
                    format!("request_id={request_id}&decision=allow"),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
    }

    /// A denial deletes the request: the CLI's status poll fails fast
    /// instead of hanging to expiry, and nothing is minted.
    #[tokio::test]
    async fn session_consent_deny_kills_request() {
        let state = void_test_state().await;
        let cookie = mint_session(&state, "op").await;
        let origin = state.config.public_api_origin();
        let (request_id, _, _, _) = open_login(&state, "10.240.3.4").await;
        let (status, json, _) = roundtrip(
            router_app(&state),
            post_form(
                "/auth/login/decision",
                Some(&cookie),
                Some(&origin),
                format!("request_id={request_id}&decision=deny"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["denied"], serde_json::Value::Bool(true));
        let (status, _, _) = roundtrip(
            router_app(&state),
            get(
                format!("/auth/cli/status?request_id={request_id}"),
                None,
                Some("10.240.3.4"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// The consent preview lists only scopes an instance-wide holding
    /// carries: project-scoped holdings and operator-session grants preview
    /// nothing.
    #[tokio::test]
    async fn consent_preview_only_lists_instance_scopes() {
        let state = void_test_state().await;
        for (principal, scopes, resource, label) in [
            (
                "proj-only",
                vec![Scope::ProjectRead],
                Resource::Project {
                    project_id: "app_1".to_string(),
                },
                "test",
            ),
            (
                "op-session-only",
                vec![Scope::InstanceAdmin],
                Resource::Instance,
                super::super::operator_core::OPERATOR_SESSION_LABEL,
            ),
        ] {
            sqlx::query("INSERT INTO principal (id, created_at) VALUES (?, ?)")
                .bind(principal)
                .bind(now_iso())
                .execute(&state.pool)
                .await
                .expect("principal");
            let _ = authority::create_grant(
                &state.pool,
                &authority::NewGrant {
                    principal_id: principal.to_string(),
                    label: label.to_string(),
                    scopes,
                    resource,
                    expires_at: None,
                },
            )
            .await
            .expect("grant");
            assert!(
                consent_preview(&state.pool, principal).await.is_empty(),
                "{principal}"
            );
        }
    }

    /// The approval page binds the request to its origin: a phishing warning,
    /// the request's age, and the loopback callback it returns the code to.
    #[tokio::test]
    async fn login_page_shows_requester_binding() {
        let state = void_test_state().await;
        let cookie = mint_session(&state, "op").await;
        let (_, _, _, _, page) = open_login_as(&state, "10.240.3.6", Some(&cookie)).await;
        assert!(
            page.contains("Approve only if you just ran"),
            "phishing warning"
        );
        assert!(
            page.contains("never for a link someone sent you"),
            "warning"
        );
        assert!(
            page.contains("created <span id=\"age\">just now</span>"),
            "age"
        );
        // The test callback parks on loopback port 9: the page names it, so
        // the operator can tell a local login from a relayed link.
        assert!(page.contains("http://localhost:9"), "callback host");
    }

    /// One-click consent refuses requests older than five minutes: a stale
    /// request is a replayed link or an abandoned attempt, not fresh intent.
    /// Refused like an expiry and deleted, so the status poll fails fast.
    #[tokio::test]
    async fn session_consent_refuses_stale_request() {
        let state = void_test_state().await;
        let cookie = mint_session(&state, "op").await;
        let origin = state.config.public_api_origin();
        let (request_id, _, _, _, _) = open_login_as(&state, "10.240.3.7", Some(&cookie)).await;
        let stale = (chrono::Utc::now() - chrono::Duration::seconds(360))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("UPDATE void_login SET created_at = ? WHERE request_id = ?")
            .bind(&stale)
            .bind(&request_id)
            .execute(&state.pool)
            .await
            .expect("backdate");
        let (status, _, _) = roundtrip(
            router_app(&state),
            post_form(
                "/auth/login/decision",
                Some(&cookie),
                Some(&origin),
                format!("request_id={request_id}&decision=allow"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, _) = roundtrip(
            router_app(&state),
            get(
                format!("/auth/cli/status?request_id={request_id}"),
                None,
                Some("10.240.3.7"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// A signed-in principal with none of the CLI's scopes gets no consent
    /// button, and the endpoint refuses just like an empty headless
    /// approval.
    #[tokio::test]
    async fn session_consent_without_scopes_refused() {
        let state = void_test_state().await;
        let cookie = mint_bare_session(&state, "nobody").await;
        let origin = state.config.public_api_origin();
        let (request_id, _, _, _, page) = open_login_as(&state, "10.240.3.5", Some(&cookie)).await;
        assert!(!page.contains("Approve this terminal"), "no consent");
        assert!(page.contains("holds none of the CLI's scopes"), "explained");
        let (status, _, _) = roundtrip(
            router_app(&state),
            post_form(
                "/auth/login/decision",
                Some(&cookie),
                Some(&origin),
                format!("request_id={request_id}&decision=allow"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// A login grant minted by an earlier `POST /auth/cli/token` cannot
    /// approve further logins through the router: the bearer path checks
    /// the granting row's label and refuses with 403 (B3).
    #[tokio::test]
    async fn login_grant_cannot_approve_further_logins() {
        let state = void_test_state().await;
        let (_, approver_bearer) =
            mint_access(&state, "tester", HUMAN_SCOPES.to_vec(), Resource::Instance).await;
        // First login: full browser flow mints the login grant bearer.
        let (request_id, verifier, cli_state, _) = open_login(&state, "10.240.1.2").await;
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/auth/cli/approve",
                Some(&approver_bearer),
                serde_json::json!({ "request_id": request_id }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, json, _) = roundtrip(
            router_app(&state),
            get(
                format!("/auth/cli/status?request_id={request_id}"),
                None,
                Some("10.240.1.2"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let code = json["code"].as_str().expect("code").to_string();
        let (status, json, _) = roundtrip(
            router_app(&state),
            post(
                "/auth/cli/token",
                None,
                serde_json::json!({ "code": code, "state": cli_state, "code_verifier": verifier }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let login_bearer = json["token"].as_str().expect("token").to_string();
        // Second login: the login grant bearer is refused as an approver.
        let (request_id, _, _, _) = open_login(&state, "10.240.1.3").await;
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/auth/cli/approve",
                Some(&login_bearer),
                serde_json::json!({ "request_id": request_id }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// A headless approval by an instance-scoped `instance:admin` grant
    /// mints the full CLI scope set, without the admin wildcard itself.
    #[tokio::test]
    async fn instance_admin_approver_mints_human_scope_set() {
        let state = void_test_state().await;
        let (request_id, _, _, _) = open_login(&state, "10.240.1.5").await;
        let (_, admin_bearer) = mint_access(
            &state,
            "admin",
            vec![Scope::InstanceAdmin],
            Resource::Instance,
        )
        .await;
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/auth/cli/approve",
                Some(&admin_bearer),
                serde_json::json!({ "request_id": request_id }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let stored: String =
            sqlx::query_scalar("SELECT scopes_json FROM void_login WHERE request_id = ?")
                .bind(&request_id)
                .fetch_one(&state.pool)
                .await
                .expect("stored scopes");
        let scopes = authority::parse_scopes(&stored);
        assert_eq!(scopes, HUMAN_SCOPES.to_vec());
        assert!(!scopes.contains(&Scope::InstanceAdmin));
    }

    /// An operator session is short-lived elevation, not an approval
    /// credential: even with the instance:admin wildcard it is refused at
    /// `/auth/cli/approve`.
    #[tokio::test]
    async fn operator_session_cannot_approve_login() {
        let state = void_test_state().await;
        let (request_id, _, _, _) = open_login(&state, "10.240.1.4").await;
        sqlx::query("INSERT INTO principal (id, created_at) VALUES ('admin', ?)")
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .expect("principal");
        let (_, operator_bearer) = authority::create_grant(
            &state.pool,
            &authority::NewGrant {
                principal_id: "admin".to_string(),
                label: super::super::operator_core::OPERATOR_SESSION_LABEL.to_string(),
                scopes: vec![Scope::InstanceAdmin],
                resource: Resource::Instance,
                expires_at: None,
            },
        )
        .await
        .expect("operator session grant");
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/auth/cli/approve",
                Some(&operator_bearer),
                serde_json::json!({ "request_id": request_id }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// The admin-socket approval-code path through the real router: a code
    /// bound to this login's challenge redeems without any bearer, and the
    /// minted login grant completes the CLI exchange.
    #[tokio::test]
    async fn approval_code_path_through_router() {
        let state = void_test_state().await;
        sqlx::query("INSERT INTO principal (id, kind, created_at) VALUES ('op1', 'operator', ?)")
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .expect("principal");
        let (verifier, _, cli_state, uri) = login_uri_parts();
        let challenge = pkce_challenge(&verifier);
        let code = authority::create_approval(
            &state.pool,
            &authority::NewApproval {
                principal_id: "op1".to_string(),
                scopes: HUMAN_SCOPES.to_vec(),
                resource: Resource::Instance,
                ttl_secs: 600,
                grant_ttl_secs: crate::authority::approve::DEFAULT_PAIRING_GRANT_TTL_SECS,
            },
            &challenge,
        )
        .await
        .expect("approval code");
        let cookie = test_login_cookie(&state).await;
        let mut req = get(uri, None, Some("10.240.1.4"));
        req.headers_mut().insert(
            "cookie",
            axum::http::HeaderValue::from_str(&cookie).unwrap(),
        );
        let (status, _, page) = roundtrip(router_app(&state), req).await;
        assert_eq!(status, StatusCode::OK);
        let marker = "Request <code>";
        let start = page.find(marker).expect("request id") + marker.len();
        let end = page[start..].find("</code>").expect("request id end") + start;
        let request_id = page[start..end].to_string();
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/auth/cli/approve",
                None,
                serde_json::json!({ "request_id": request_id, "approval_code": code }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, json, _) = roundtrip(
            router_app(&state),
            get(
                format!("/auth/cli/status?request_id={request_id}"),
                None,
                Some("10.240.1.4"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["approved"], true);
        let code = json["code"].as_str().expect("code").to_string();
        let (status, json, _) = roundtrip(
            router_app(&state),
            post(
                "/auth/cli/token",
                None,
                serde_json::json!({ "code": code, "state": cli_state, "code_verifier": verifier }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(json["token"].as_str().expect("token").starts_with("nt_"));
    }

    /// An approval code reserved for one project cannot mint an
    /// install-wide login grant: the redeem refuses with 403 and the login
    /// stays unapproved (blocker 1).
    #[tokio::test]
    async fn scoped_approval_code_cannot_mint_login_grant() {
        let state = void_test_state().await;
        sqlx::query("INSERT INTO principal (id, kind, created_at) VALUES ('op2', 'operator', ?)")
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .expect("principal");
        let (verifier, _, _, uri) = login_uri_parts();
        let challenge = pkce_challenge(&verifier);
        let code = authority::create_approval(
            &state.pool,
            &authority::NewApproval {
                principal_id: "op2".to_string(),
                scopes: vec![Scope::ProjectRead],
                resource: Resource::Project {
                    project_id: "app_1".to_string(),
                },
                ttl_secs: 600,
                grant_ttl_secs: crate::authority::approve::DEFAULT_PAIRING_GRANT_TTL_SECS,
            },
            &challenge,
        )
        .await
        .expect("approval code");
        let cookie = test_login_cookie(&state).await;
        let mut req = get(uri, None, Some("10.240.1.5"));
        req.headers_mut().insert(
            "cookie",
            axum::http::HeaderValue::from_str(&cookie).unwrap(),
        );
        let (status, _, page) = roundtrip(router_app(&state), req).await;
        assert_eq!(status, StatusCode::OK);
        let marker = "Request <code>";
        let start = page.find(marker).expect("request id") + marker.len();
        let end = page[start..].find("</code>").expect("request id end") + start;
        let request_id = page[start..end].to_string();
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/auth/cli/approve",
                None,
                serde_json::json!({ "request_id": request_id, "approval_code": code }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Refused before the single-use claim: the same code still reads
        // as reserved (not spent) on a second attempt.
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/auth/cli/approve",
                None,
                serde_json::json!({ "request_id": request_id, "approval_code": code }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, json, _) = roundtrip(
            router_app(&state),
            get(
                format!("/auth/cli/status?request_id={request_id}"),
                None,
                Some("10.240.1.5"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["approved"], false);
    }

    /// A flood of login requests from one IP spends only that IP's budget:
    /// past 30 opens in ten minutes its own requests 429 while another
    /// address still opens fine. The peer is Caddy (loopback), the production
    /// path: the limiter keys by the header Caddy set. Documentation ranges
    /// stand in for visitors: a loopback/private header would skip the
    /// per-IP bucket entirely (see below), so the flood must carry a
    /// remotely-routable address.
    #[tokio::test]
    async fn login_flood_from_one_ip_does_not_block_another() {
        let state = void_test_state().await;
        let app = router_app(&state);
        for _ in 0..30 {
            let (_, _, _, uri) = login_uri_parts();
            let res = app
                .clone()
                .oneshot(get_with_peer(
                    uri,
                    None,
                    Some("198.51.100.9"),
                    Some("127.0.0.1:4123"),
                ))
                .await
                .expect("oneshot");
            assert_eq!(res.status(), StatusCode::FOUND);
        }
        let (_, _, _, uri) = login_uri_parts();
        let (status, _, _) = roundtrip(
            app.clone(),
            get_with_peer(uri, None, Some("198.51.100.9"), Some("127.0.0.1:4123")),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        let (_, _, _, uri) = login_uri_parts();
        let (status, _, _) = roundtrip(
            app,
            get_with_peer(uri, None, Some("198.51.100.10"), Some("127.0.0.1:4123")),
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
    }

    /// Forged forwarding headers open no new bucket: with a loopback peer
    /// the limiter keys only by `X-Noite-Client-Ip`, so rotating
    /// `X-Forwarded-For` / `CF-Connecting-IP` across the flood still shares
    /// the one header bucket (and stays ignorable when distinct).
    #[tokio::test]
    async fn login_limiter_ignores_forged_forwarding_headers() {
        let state = void_test_state().await;
        let app = router_app(&state);
        for i in 0..30 {
            let (_, _, _, uri) = login_uri_parts();
            let mut req = get_with_peer(uri, None, Some("192.0.2.20"), Some("127.0.0.1:4123"));
            req.headers_mut().insert(
                "x-forwarded-for",
                format!("198.51.100.{i}").parse().expect("header"),
            );
            req.headers_mut().insert(
                "cf-connecting-ip",
                format!("203.0.113.{i}").parse().expect("header"),
            );
            let res = app.clone().oneshot(req).await.expect("oneshot");
            assert_eq!(res.status(), StatusCode::FOUND);
        }
        // Same edge header, fresh forged values: still the same bucket.
        let (_, _, _, uri) = login_uri_parts();
        let mut req = get_with_peer(uri, None, Some("192.0.2.20"), Some("127.0.0.1:4123"));
        req.headers_mut()
            .insert("x-forwarded-for", "198.51.100.200".parse().expect("header"));
        req.headers_mut()
            .insert("cf-connecting-ip", "203.0.113.200".parse().expect("header"));
        let (status, _, _) = roundtrip(app.clone(), req).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        // A different edge header is a different bucket even when the
        // forged headers match: they contribute nothing to the key.
        let (_, _, _, uri) = login_uri_parts();
        let mut req = get_with_peer(uri, None, Some("192.0.2.21"), Some("127.0.0.1:4123"));
        req.headers_mut()
            .insert("x-forwarded-for", "198.51.100.200".parse().expect("header"));
        let (status, _, _) = roundtrip(app, req).await;
        assert_eq!(status, StatusCode::FOUND);
    }

    /// A non-loopback peer is keyed by its own address: a client reaching
    /// the runner directly cannot spend another bucket by forging the
    /// edge header, and one peer's flood never throttles another peer.
    #[tokio::test]
    async fn login_limiter_keys_non_loopback_peer_by_its_address() {
        let state = void_test_state().await;
        let app = router_app(&state);
        for i in 0..30 {
            let (_, _, _, uri) = login_uri_parts();
            let res = app
                .clone()
                .oneshot(get_with_peer(
                    uri,
                    None,
                    Some(&format!("10.240.11.{i}")),
                    Some("203.0.113.7:8421"),
                ))
                .await
                .expect("oneshot");
            assert_eq!(res.status(), StatusCode::FOUND);
        }
        // Fresh header, same peer: the peer's own budget is spent.
        let (_, _, _, uri) = login_uri_parts();
        let (status, _, _) = roundtrip(
            app.clone(),
            get_with_peer(uri, None, Some("10.240.11.250"), Some("203.0.113.7:8421")),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        // Another peer is unaffected.
        let (_, _, _, uri) = login_uri_parts();
        let (status, _, _) = roundtrip(
            app,
            get_with_peer(uri, None, Some("10.240.11.250"), Some("203.0.113.8:8421")),
        )
        .await;
        assert_eq!(status, StatusCode::FOUND);
    }

    /// A loopback or private edge header skips the per-IP bucket: Caddy
    /// resolved no real visitor (an unlisted proxy in front, a direct
    /// loopback hit), so keying by it would throttle the whole install as
    /// one client. Past the 30-per-ten-minutes budget every request still
    /// opens; only the global pending cap bounds the flood.
    #[tokio::test]
    async fn login_limiter_skips_loopback_and_private_headers() {
        let state = void_test_state().await;
        let app = router_app(&state);
        for header in [
            "127.0.0.1",
            "10.240.99.9",
            "fd00::99",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.7",
        ] {
            for _ in 0..40 {
                let (_, _, _, uri) = login_uri_parts();
                let res = app
                    .clone()
                    .oneshot(get_with_peer(
                        uri,
                        None,
                        Some(header),
                        Some("127.0.0.1:4123"),
                    ))
                    .await
                    .expect("oneshot");
                assert_eq!(res.status(), StatusCode::FOUND, "header {header}");
            }
        }
        // A missing header is the same unresolved client, not an "unknown"
        // bucket every direct hit would share.
        for _ in 0..40 {
            let (_, _, _, uri) = login_uri_parts();
            let (status, _, _) = roundtrip(
                app.clone(),
                get_with_peer(uri, None, None, Some("127.0.0.1:4123")),
            )
            .await;
            assert_eq!(status, StatusCode::FOUND);
        }
    }

    /// Expired login rows are refused in status, approve, and token alike
    /// through the real router (B5): status 400s, approve 400s on the dead
    /// row even without a bearer, and an approved-but-unredeemed row past
    /// its TTL cannot be exchanged at `/auth/cli/token`.
    #[tokio::test]
    async fn expired_login_rows_are_refused() {
        let state = void_test_state().await;
        sqlx::query(
            "INSERT INTO void_login (request_id, code_digest, revealed_code, cli_state, code_challenge, created_at, expires_at, approved, consumed) \
             VALUES ('req_old', 'd', 'code_old', 's', 'challenge', ?, ?, 0, 0)",
        )
        .bind(now_iso())
        .bind(past_iso())
        .execute(&state.pool)
        .await
        .expect("login row");
        let (status, _, _) = roundtrip(
            router_app(&state),
            get(
                "/auth/cli/status?request_id=req_old".to_string(),
                None,
                Some("10.240.1.6"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // No bearer either: the row is gone before identity matters.
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/auth/cli/approve",
                None,
                serde_json::json!({ "request_id": "req_old" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // The token leg: an approved row past its TTL refuses the exchange.
        sqlx::query("INSERT INTO principal (id, created_at) VALUES ('tester', ?)")
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .expect("principal");
        sqlx::query(
            "INSERT INTO void_login (request_id, code_digest, revealed_code, cli_state, code_challenge, \
             principal_id, scopes_json, resource_type, approved, consumed, created_at, expires_at, grant_expires_at) \
             VALUES ('req_stale', ?, 'code_stale', 's', 'challenge', 'tester', ?, 'instance', 1, 0, ?, ?, ?)",
        )
        .bind(digest("code_stale"))
        .bind(crate::authority::scopes_json(&HUMAN_SCOPES))
        .bind(now_iso())
        .bind(past_iso())
        .bind(past_iso())
        .execute(&state.pool)
        .await
        .expect("login row");
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/auth/cli/token",
                None,
                serde_json::json!({
                    "code": "code_stale",
                    "state": "s",
                    "code_verifier": "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// A successful exchange through the real router nulls the cleartext
    /// code by request id, and the spent code cannot be exchanged twice
    /// (B5).
    #[tokio::test]
    async fn token_exchange_nulls_revealed_code() {
        let state = void_test_state().await;
        sqlx::query("INSERT INTO principal (id, created_at) VALUES ('tester', ?)")
            .bind(now_iso())
            .execute(&state.pool)
            .await
            .expect("principal");
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = pkce_challenge(verifier);
        let code = "code_live_1";
        sqlx::query(
            "INSERT INTO void_login (request_id, code_digest, revealed_code, cli_state, code_challenge, \
             principal_id, scopes_json, resource_type, approved, consumed, created_at, expires_at, grant_expires_at) \
             VALUES ('req_live', ?, ?, 'st_live', ?, 'tester', ?, 'instance', 1, 0, ?, ?, ?)",
        )
        .bind(digest(code))
        .bind(code)
        .bind(&challenge)
        .bind(crate::authority::scopes_json(&HUMAN_SCOPES))
        .bind(now_iso())
        .bind(future_iso())
        .bind(future_iso())
        .execute(&state.pool)
        .await
        .expect("login row");
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/auth/cli/token",
                None,
                serde_json::json!({ "code": code, "state": "st_live", "code_verifier": verifier }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let row: (String,) =
            sqlx::query_as("SELECT revealed_code FROM void_login WHERE request_id = 'req_live'")
                .fetch_one(&state.pool)
                .await
                .expect("row");
        assert!(row.0.is_empty(), "cleartext code nulled after exchange");
        // The spent code is single-use.
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/auth/cli/token",
                None,
                serde_json::json!({ "code": code, "state": "st_live", "code_verifier": verifier }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// Project creation needs `project:deploy` on an instance grant: a
    /// read-only grant is refused, a project-scoped grant is refused, and
    /// a deploy grant reaches the idempotent create (B2).
    #[tokio::test]
    async fn project_create_needs_deploy() {
        let state = void_test_state().await;
        insert_app(&state).await;
        let (_, read_only) = mint_access(
            &state,
            "reader",
            vec![Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/projects",
                Some(&read_only),
                serde_json::json!({ "slug": "void-test" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (_, project_scoped) = mint_access(
            &state,
            "ci-bot",
            PROJECT_TOKEN_SCOPES.to_vec(),
            Resource::Project {
                project_id: "app_1".to_string(),
            },
        )
        .await;
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/projects",
                Some(&project_scoped),
                serde_json::json!({ "slug": "void-test" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Control: a deploy grant reaches the idempotent create, which
        // returns the existing slug without creating anything new.
        let (_, deploy) = mint_access(
            &state,
            "tester",
            vec![Scope::ProjectRead, Scope::ProjectDeploy],
            Resource::Instance,
        )
        .await;
        let (status, json, _) = roundtrip(
            router_app(&state),
            post(
                "/projects",
                Some(&deploy),
                serde_json::json!({ "slug": "void-test" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["id"], "app_1");
    }

    /// Project deletion is limited to Void-created projects: even an
    /// instance-scoped deploy grant or an instance admin cannot delete a
    /// git-sourced app here (B2). The human-login deletion path for a
    /// Void-created project lives in `project_admin::tests`.
    #[tokio::test]
    async fn project_delete_authorization() {
        let state = void_test_state().await;
        insert_app(&state).await;
        let (_, deploy) = mint_access(
            &state,
            "tester",
            vec![Scope::ProjectDeploy],
            Resource::Instance,
        )
        .await;
        let (status, _, _) = roundtrip(
            router_app(&state),
            delete("/projects/app_1".to_string(), &deploy),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (_, admin) = mint_access(
            &state,
            "root",
            vec![Scope::InstanceAdmin],
            Resource::Instance,
        )
        .await;
        // app_1 has no Void marker: even an admin cannot delete it here.
        let (status, _, _) = roundtrip(
            router_app(&state),
            delete("/projects/app_1".to_string(), &admin),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// An instance-scoped `instance:admin` approver holds every CLI scope;
    /// project- and target-scoped copies of the wildcard do not widen.
    #[test]
    fn instance_admin_approver_holds_every_login_scope() {
        for scope in HUMAN_SCOPES {
            assert!(login_scope_held(
                &[Scope::InstanceAdmin],
                &Resource::Instance,
                scope
            ));
            assert!(!login_scope_held(
                &[Scope::InstanceAdmin],
                &Resource::Project {
                    project_id: "p".to_string()
                },
                scope
            ));
            assert!(!login_scope_held(
                &[Scope::InstanceAdmin],
                &Resource::Target {
                    project_id: "p".to_string(),
                    target_id: "t".to_string(),
                },
                scope
            ));
        }
        assert!(login_scope_held(
            &[Scope::ProjectRead],
            &Resource::Instance,
            Scope::ProjectRead
        ));
        assert!(!login_scope_held(
            &[Scope::ProjectRead],
            &Resource::Instance,
            Scope::InstanceDomains
        ));
    }

    /// The project-token list shows only tokens minted through the token
    /// route, never another project bearer the caller happens to hold.
    #[tokio::test]
    async fn token_list_shows_only_minted_project_tokens() {
        let state = void_test_state().await;
        insert_app(&state).await;
        let (_, deploy) = mint_access(
            &state,
            "tester",
            vec![Scope::ProjectDeploy, Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let _ = authority::create_grant(
            &state.pool,
            &authority::NewGrant {
                principal_id: "tester".to_string(),
                label: "oauth access".to_string(),
                scopes: vec![Scope::ProjectDeploy, Scope::ProjectRead],
                resource: Resource::Project {
                    project_id: "app_1".to_string(),
                },
                expires_at: None,
            },
        )
        .await
        .expect("plain project bearer");
        let (status, created, _) = roundtrip(
            router_app(&state),
            post(
                "/projects/app_1/tokens",
                Some(&deploy),
                serde_json::json!({"name": "ci"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let minted_id = created["id"].as_str().expect("minted id").to_string();
        let (status, listed, _) = roundtrip(
            router_app(&state),
            get("/projects/app_1/tokens".to_string(), Some(&deploy), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        let rows = listed.as_array().expect("rows");
        assert_eq!(rows.len(), 1, "{listed}");
        assert_eq!(rows[0]["id"], minted_id.as_str());
    }

    /// Renew through the router rotates the bearer: the new token works,
    /// the old one reads as expired, and a read-only grant cannot renew.
    #[tokio::test]
    async fn renew_rotates_bearer() {
        let state = void_test_state().await;
        insert_app(&state).await;
        let (_, deploy) = mint_access(
            &state,
            "tester",
            vec![Scope::ProjectDeploy],
            Resource::Instance,
        )
        .await;
        let (status, json, _) = roundtrip(
            router_app(&state),
            post(
                "/projects/app_1/tokens",
                Some(&deploy),
                serde_json::json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let credential_id = json["id"].as_str().expect("id").to_string();
        let old_token = json["token"].as_str().expect("token").to_string();
        let (status, json, _) = roundtrip(
            router_app(&state),
            post(
                &format!("/projects/app_1/tokens/{credential_id}/renew"),
                Some(&deploy),
                serde_json::json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let new_token = json["token"].as_str().expect("token").to_string();
        assert_ne!(new_token, old_token);
        // Renew is revoke + reissue: the receipt carries the new row id.
        assert_ne!(json["id"].as_str().expect("id"), credential_id);
        let (status, _, _) = roundtrip(
            router_app(&state),
            get("/me".to_string(), Some(&new_token), Some("10.240.1.8")),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, json, _) = roundtrip(
            router_app(&state),
            get("/me".to_string(), Some(&old_token), Some("10.240.1.8")),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(json["error"], "invalid or expired token");
        // A read-only grant cannot renew someone else's credential.
        let (_, read_only) = mint_access(
            &state,
            "reader",
            vec![Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                &format!("/projects/app_1/tokens/{credential_id}/renew"),
                Some(&read_only),
                serde_json::json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// The upload size bound holds through the router: a declared asset
    /// past 64 MiB is refused at URL minting, and PUT bytes past the
    /// declared size are refused at the PUT (#1).
    #[tokio::test]
    async fn upload_size_bound_through_router() {
        let state = void_test_state().await;
        insert_app(&state).await;
        let (_, deploy) = mint_access(
            &state,
            "tester",
            vec![Scope::ProjectDeploy],
            Resource::Instance,
        )
        .await;
        let hex = "ab".repeat(16);
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/projects/app_1/deploy/upload-urls",
                Some(&deploy),
                serde_json::json!({ "assets": [{
                    "blake3": hex, "md5": hex,
                    "size": 65 * 1024 * 1024, "contentType": "application/octet-stream",
                }] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // A 10-byte declaration mints fine; a 2 MiB PUT against it 413s
        // before anything touches the store.
        let (status, json, _) = roundtrip(
            router_app(&state),
            post(
                "/projects/app_1/deploy/upload-urls",
                Some(&deploy),
                serde_json::json!({ "assets": [{
                    "blake3": hex, "md5": hex,
                    "size": 10, "contentType": "application/octet-stream",
                }] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let url = json["urls"][hex]["url"].as_str().expect("url").to_string();
        let path = url
            .split_at(url.find("/void-upload/").expect("path"))
            .1
            .to_string();
        let (status, _, _) = roundtrip(
            router_app(&state),
            put_bytes(path, vec![0u8; 2 * 1024 * 1024]),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    /// A deploy's `workerInput` cannot borrow another project's uploaded
    /// modules: the finalize only matches received rows for its own
    /// project and staging id (#3).
    #[tokio::test]
    async fn worker_input_cannot_borrow_another_projects_uploads() {
        let state = void_test_state().await;
        insert_app(&state).await;
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('app_2', 'void-other', 'o', 'void-other', 'g', 'b', ?, ?)",
        )
        .bind(now_iso())
        .bind(now_iso())
        .execute(&state.pool)
        .await
        .expect("app row");
        insert_void_marker(&state, "app_1").await;
        insert_void_marker(&state, "app_2").await;
        // Project B uploads one module and receives it.
        let staging_b = "123e4567-e89b-12d3-a456-426614174000";
        sqlx::query(
            "INSERT INTO void_upload (token_digest, project_id, kind, staging_id, name, sha256, size, received, created_at, expires_at) \
             VALUES ('tok', 'app_2', 'worker', ?, 'index.js', ?, 12, 1, ?, ?)",
        )
        .bind(staging_b)
        .bind("aa".to_string().repeat(32))
        .bind(now_iso())
        .bind(future_iso())
        .execute(&state.pool)
        .await
        .expect("upload row");
        let (_, deploy) = mint_access(
            &state,
            "tester",
            vec![Scope::ProjectDeploy],
            Resource::Instance,
        )
        .await;
        // Project A finalizes naming B's staging id: no rows match under
        // (staging_b, app_1), so the deploy is refused.
        let (status, _, _) = roundtrip(
            router_app(&state),
            post(
                "/projects/app_1/deploy",
                Some(&deploy),
                serde_json::json!({
                    "manifest": { "version": 8 },
                    "workerInput": {
                        "id": staging_b,
                        "modules": [{ "name": "index.js", "sha256": "aa".repeat(32) }],
                    },
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// A crafted `redirect` carrying markup cannot break out of the login
    /// page: the script block carries it `\uXXXX`-escaped and the page
    /// holds no raw copy of the payload (B4).
    #[tokio::test]
    async fn login_page_escapes_injected_markup() {
        let state = void_test_state().await;
        // Raw markup in the callback state: `pct` does the single encoding
        // the query parser undoes, so the page must escape the real `<`.
        let payload = "</script><script>alert(1)</script>";
        let redirect = format!("http://localhost:9/callback?state=x{payload}");
        let (verifier, challenge) = {
            use base64::Engine as _;
            let v: String =
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
            let c = pkce_challenge(&v);
            (v, c)
        };
        let uri = format!(
            "/auth/login?redirect={}&provider=noite&code_challenge={}&code_challenge_method=S256",
            pct(&redirect),
            challenge,
        );
        let cookie = mint_session(&state, "op").await;
        let mut req = get(uri, None, Some("10.240.1.9"));
        req.headers_mut().insert(
            "cookie",
            axum::http::HeaderValue::from_str(&cookie).unwrap(),
        );
        let (status, _, page) = roundtrip(router_app(&state), req).await;
        assert_eq!(status, StatusCode::OK);
        // The template owns the single `<script>` element; the payload's
        // tags arrive `\u`-escaped inside the JSON string, where the
        // parens are inert string content, never markup.
        assert!(page.matches("<script").count() <= 2);
        assert!(!page.contains("</script><script>"));
        assert!(page.contains("\\u003c/script\\u003e\\u003cscript\\u003e"));
        let _ = verifier;
    }

    /// The stock CLI's exact login sequence through the real router, plus
    /// the stale-credential probe every `void connect` starts with: a dead
    /// stored bearer must read as `invalid or expired token` — the code the
    /// CLI's `isExpiredTokenError` keys on — so connect starts a fresh
    /// browser login instead of aborting on a plaintext 401 it cannot
    /// classify.
    #[tokio::test]
    async fn cli_login_sequence_through_router() {
        let state = void_test_state().await;
        let app = || router_app(&state);
        let ip = Some("10.240.1.7");
        // The CLI's discovery probe and stored-credential check come first:
        // a dead bearer must carry the code its expiry matcher reads.
        let (status, json, _) = roundtrip(app(), get("/me".to_string(), Some("nt_dead"), ip)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(json["error"], "invalid or expired token");
        let (status, json, _) = roundtrip(app(), get("/me".to_string(), None, ip)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(json["error"], "missing token");

        // `runPlatformLogin`: PKCE pair plus the localhost callback state.
        let (verifier, _, cli_state, login_uri) = login_uri_parts();
        // Signed out, the login URL bounces to Noite ID's operator hand-off.
        let (status, _, _) = roundtrip(app(), get(login_uri.clone(), None, ip)).await;
        assert_eq!(status, StatusCode::FOUND);
        let cookie = mint_session(&state, "tester").await;
        let mut req = get(login_uri, None, ip);
        req.headers_mut().insert(
            "cookie",
            axum::http::HeaderValue::from_str(&cookie).unwrap(),
        );
        let (status, _, page) = roundtrip(app(), req).await;
        assert_eq!(status, StatusCode::OK);
        let marker = "Request <code>";
        let start = page.find(marker).expect("request id") + marker.len();
        let end = page[start..].find("</code>").expect("request id end") + start;
        let request_id = page[start..end].to_string();

        // The fake browser: approve with the operator grant, poll status.
        let (_, approver_bearer) =
            mint_access(&state, "tester", HUMAN_SCOPES.to_vec(), Resource::Instance).await;
        let (status, _, _) = roundtrip(
            app(),
            post(
                "/auth/cli/approve",
                Some(&approver_bearer),
                serde_json::json!({ "request_id": request_id }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, json, _) = roundtrip(
            app(),
            get(
                format!("/auth/cli/status?request_id={request_id}"),
                None,
                ip,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["approved"], true);
        let code = json["code"].as_str().expect("code").to_string();

        // `exchangeLoginCode`: single POST, no credential, verifier in body.
        let (status, json, _) = roundtrip(
            app(),
            post(
                "/auth/cli/token",
                None,
                serde_json::json!({ "code": code, "state": cli_state, "code_verifier": verifier }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let token = json["token"].as_str().expect("token").to_string();
        assert!(token.starts_with("nt_"));

        // `whoami` with the stored bearer: the operator's own identity.
        let (status, json, _) = roundtrip(app(), get("/me".to_string(), Some(&token), ip)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["id"], "tester");
        assert_eq!(json["login"], "operator");
    }

    /// B2: the stubs sit behind `grant_middleware` — no bearer reads as a
    /// JSON 401 on a project stub and an account stub, and a dead bearer
    /// reads as the expired-token code the CLI keys a fresh login on.
    #[tokio::test]
    async fn stub_routes_reject_anonymous_bearers() {
        let state = void_test_state().await;
        insert_app(&state).await;
        let app = || router_app(&state);
        for uri in [
            "/projects/app_1/domains".to_string(),
            "/github/installations".to_string(),
        ] {
            let (status, json, _) =
                roundtrip(app(), get(uri.clone(), None, Some("10.240.2.1"))).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(json["error"], "missing token", "{uri}");
            let (status, json, _) =
                roundtrip(app(), get(uri.clone(), Some("nt_dead"), Some("10.240.2.1"))).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(json["error"], "invalid or expired token", "{uri}");
        }
    }

    async fn insert_second_app(state: &AppState) {
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES ('app_2', 'void-other', 'o', 'void-other', 'g', 'b', ?, ?)",
        )
        .bind(now_iso())
        .bind(now_iso())
        .execute(&state.pool)
        .await
        .expect("app row");
    }

    /// B2: a project-B token on project A's stub routes gets 403, never a
    /// 501 sentence and never a cross-project read.
    #[tokio::test]
    async fn foreign_project_token_cannot_touch_project_a_stubs() {
        let state = void_test_state().await;
        insert_app(&state).await;
        insert_second_app(&state).await;
        let (_, b_token) = mint_access(
            &state,
            "ci-b",
            PROJECT_TOKEN_SCOPES.to_vec(),
            Resource::Project {
                project_id: "app_2".to_string(),
            },
        )
        .await;
        for uri in [
            "/projects/app_1/domains",
            "/projects/app_1/members",
            "/projects/app_1/zero-trust",
            "/projects/app_1/github",
            "/projects/app_1/database-url",
        ] {
            let (status, json, _) = roundtrip(
                router_app(&state),
                get(uri.to_string(), Some(&b_token), Some("10.240.2.2")),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(json["error"], "forbidden", "{uri}");
        }
    }

    /// B2: the project's own read token hears the refusal in the right
    /// shape — capability stubs name the capability, plain stubs carry no
    /// `capability` key.
    #[tokio::test]
    async fn own_read_token_hears_stub_refusals() {
        let state = void_test_state().await;
        insert_app(&state).await;
        let (_, reader) = mint_access(
            &state,
            "reader",
            vec![Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let app = || router_app(&state);
        for (uri, capability) in [
            ("/projects/app_1/email/usage", "email"),
            ("/projects/app_1/github", "githubActions"),
        ] {
            let (status, json, _) = roundtrip(
                app(),
                get(uri.to_string(), Some(&reader), Some("10.240.2.3")),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{uri}");
            assert_eq!(json["error"], "platform capability unavailable", "{uri}");
            assert_eq!(json["capability"], capability, "{uri}");
        }
        for uri in ["/projects/app_1/members", "/projects/app_1/database-url"] {
            let (status, json, _) = roundtrip(
                app(),
                get(uri.to_string(), Some(&reader), Some("10.240.2.3")),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{uri}");
            assert_eq!(json["error"], "unsupported", "{uri}");
            assert!(json.get("capability").is_none(), "{uri}");
        }
        // Zero Trust status is implemented: a read grant reads it.
        let (status, json, _) = roundtrip(
            app(),
            get(
                "/projects/app_1/zero-trust".to_string(),
                Some(&reader),
                Some("10.240.2.3"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        assert_eq!(json["project"]["effective_protected"], false);
    }

    /// B2: a read-only token cannot take the mutating verbs — the split
    /// handlers gate POST/PUT/PATCH/DELETE on the deploy scope.
    #[tokio::test]
    async fn read_only_token_cannot_mutate_domains() {
        let state = void_test_state().await;
        insert_app(&state).await;
        let (_, reader) = mint_access(
            &state,
            "reader",
            vec![Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let (status, json, _) = roundtrip(
            router_app(&state),
            post(
                "/projects/app_1/domains",
                Some(&reader),
                serde_json::json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(json["error"], "forbidden");
        let (status, json, _) = roundtrip(
            router_app(&state),
            delete("/projects/app_1/domains/d_x".to_string(), &reader),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(json["error"], "forbidden");
        // The split PUT halves gate on deploy too.
        let (status, json, _) = roundtrip(
            router_app(&state),
            put(
                "/projects/app_1/database-url",
                Some(&reader),
                serde_json::json!({ "url": "https://db.example" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(json["error"], "forbidden");
    }

    /// B1: an over-size manifest never reaches validation — refused with
    /// `invalid_manifest` at deploy.
    #[tokio::test]
    async fn oversize_manifest_refused_through_router() {
        let state = void_test_state().await;
        insert_app(&state).await;
        let (_, deploy) = mint_access(
            &state,
            "tester",
            vec![Scope::ProjectDeploy],
            Resource::Instance,
        )
        .await;
        let big = "x".repeat(600 * 1024);
        let (status, json, _) = roundtrip(
            router_app(&state),
            post(
                "/projects/app_1/deploy",
                Some(&deploy),
                serde_json::json!({ "manifest": { "version": 8, "pad": big } }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json["error"], "invalid_manifest");
    }

    /// B1/B2: the deployments list emits the bounded projection as a JSON
    /// string — it parses, carries the keys the CLI reads, and never the
    /// stored `vars` or unbounded padding.
    #[tokio::test]
    async fn deployments_list_emits_bounded_projection() {
        let state = void_test_state().await;
        insert_app(&state).await;
        sqlx::raw_sql(crate::deployment_target::store::SCHEMA_TARGETS)
            .execute(&state.pool)
            .await
            .expect("targets schema");
        let now = now_iso();
        sqlx::query(
            "INSERT INTO deployment_target (id, app_id, kind, source_ref, serving_deployment_id, created_at, updated_at) \
             VALUES ('tgt_1', 'app_1', 'production', 'production', 'dep_1', ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&state.pool)
        .await
        .expect("target");
        sqlx::query(
            "INSERT INTO target_deployment (id, target_id, generation, sha, intent, status, created_at, updated_at) \
             VALUES ('dep_1', 'tgt_1', 1, 'abc', 'deploy', 'serving', ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&state.pool)
        .await
        .expect("attempt");
        let stored = serde_json::json!({
            "version": 8,
            "type": "workers",
            "framework": "none",
            "revalidate": 60,
            "pathRevalidate": { "/x": 1 },
            "live": { "bindingName": "LIVE", "className": "Live", "extra": "drop" },
            "vars": { "SECRET_LIKE": "must-not-list" },
            "pad": "y".repeat(9000),
        });
        let stored_str = serde_json::to_string(&stored).expect("stored");
        sqlx::query(
            "INSERT INTO void_deployment_meta (deployment_id, client_sha, synthetic_sha, manifest_json, artifact_digest, asset_manifest_json, created_at) \
             VALUES ('dep_1', 'deadbee', 's', ?, 'd', '{}', ?)",
        )
        .bind(&stored_str)
        .bind(&now)
        .execute(&state.pool)
        .await
        .expect("meta");
        let (_, reader) = mint_access(
            &state,
            "reader",
            vec![Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let (status, json, _) = roundtrip(
            router_app(&state),
            get(
                "/projects/app_1/deployments".to_string(),
                Some(&reader),
                Some("10.240.2.4"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let manifest = json["deployments"][0]["manifest"]
            .as_str()
            .expect("manifest string");
        let parsed: serde_json::Value = serde_json::from_str(manifest).expect("manifest parses");
        assert_eq!(parsed["type"], "workers");
        assert_eq!(parsed["framework"], "none");
        assert_eq!(parsed["live"]["bindingName"], "LIVE");
        assert_eq!(parsed["live"]["className"], "Live");
        assert!(parsed.get("vars").is_none(), "vars never listed");
        assert!(parsed.get("pad").is_none(), "unbounded keys never listed");
        assert!(manifest.len() < 1024, "projection stays bounded");
    }

    #[tokio::test]
    async fn void_115_discovery_and_capabilities() {
        let state = void_test_state().await;
        let ip = Some("10.240.9.1");
        let (status, disc, _) = roundtrip(
            router_app(&state),
            get("/.well-known/void-platform".to_string(), None, ip),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(disc["platformVersion"], "1.18.1", "{disc}");
        assert_eq!(disc["workerModuleStore"], true, "{disc}");
        assert_eq!(disc["capabilities"]["images"], false, "{disc}");
        let (status, caps, _) = roundtrip(
            router_app(&state),
            get("/capabilities".to_string(), None, ip),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(caps["originalSources"], true, "{caps}");
        for (name, want) in [
            ("skipMigrations", false),
            ("d1ReadReplication", false),
            ("browserRun", false),
            ("flagship", false),
            ("images", false),
            ("workersAi", false),
            ("workerSettings", true),
        ] {
            assert_eq!(caps[name], want, "{name}: {caps}");
        }
        assert_eq!(caps["acceptsExecutionPlans"], true, "{caps}");
        assert_eq!(caps["migrationProtocolVersion"], 2, "{caps}");
        assert_eq!(caps["supportedClassifierVersions"], serde_json::json!([1]));
    }

    #[tokio::test]
    async fn void_115_store_upload_and_missing_finalize() {
        let mut state = void_test_state().await;
        let (s3, _objects) = crate::testutil::spawn_stateful_s3_stub().await;
        let mut cfg = crate::config::config_for_tests();
        cfg.work_dir = state.config.work_dir.clone();
        cfg.s3_endpoint = s3.clone();
        cfg.s3_public_endpoint = s3;
        state.config = std::sync::Arc::new(cfg);
        insert_app(&state).await;
        insert_void_marker(&state, "app_1").await;
        let (_, deploy) = mint_access(
            &state,
            "deployer",
            vec![Scope::ProjectDeploy],
            Resource::Project {
                project_id: "app_1".to_string(),
            },
        )
        .await;
        let module_sha = "aa".repeat(32);
        let original_sha = "cc".repeat(32);
        let (status, json, _) = roundtrip(
            router_app(&state),
            post(
                "/projects/app_1/deploy/worker-upload-urls",
                Some(&deploy),
                serde_json::json!({
                    "modules": [{
                        "name": "index.js",
                        "size": 4,
                        "sha256": module_sha,
                        "md5": "bb".repeat(16),
                    }],
                    "store": true,
                    "originalSources": {
                        "size": 3,
                        "sha256": original_sha,
                        "md5": "dd".repeat(16),
                    },
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{json}");
        let uploads = json["uploads"]
            .as_object()
            .unwrap_or_else(|| panic!("store response must use uploads: {json}"));
        assert_eq!(uploads.len(), 2, "{json}");
        assert!(uploads.contains_key(&module_sha), "{json}");
        assert!(uploads.contains_key(&original_sha), "{json}");
        let staging_id = json["id"].as_str().expect("id").to_string();
        let (status, json, _) = roundtrip(
            router_app(&state),
            post(
                "/projects/app_1/deploy",
                Some(&deploy),
                serde_json::json!({
                    "manifest": {"version": 7, "bindings": {}, "workerMain": "index.js"},
                    "workerInput": {
                        "id": staging_id,
                        "store": true,
                        "modules": [{"name": "index.js", "size": 4, "sha256": module_sha}],
                    },
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{json}");
        assert_eq!(json["error"], "worker_modules_missing", "{json}");
        assert_eq!(json["missing"], serde_json::json!([module_sha]), "{json}");
    }

    #[tokio::test]
    async fn void_115_refusal_routes_are_loud_501s() {
        let state = void_test_state().await;
        insert_app(&state).await;
        insert_void_marker(&state, "app_1").await;
        let (_, reader) = mint_access(
            &state,
            "reader",
            vec![Scope::ProjectRead],
            Resource::Project {
                project_id: "app_1".to_string(),
            },
        )
        .await;
        let (_, deploy) = mint_access(
            &state,
            "deployer",
            vec![Scope::ProjectDeploy],
            Resource::Project {
                project_id: "app_1".to_string(),
            },
        )
        .await;
        for path in [
            "/projects/app_1/email/operations/op-1",
            "/projects/app_1/email/destinations",
            "/projects/app_1/email/settings",
            "/projects/app_1/email/domains",
            "/projects/app_1/email/domains/example.com",
        ] {
            let (status, json, _) = roundtrip(
                router_app(&state),
                get(path.to_string(), Some(&reader), Some("10.240.9.2")),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{path}: {json}");
            assert_eq!(json["capability"], "email", "{path}: {json}");
        }
        let body = || serde_json::json!({});
        for (method, path, capability) in [
            ("POST", "/projects/app_1/email/destinations", "email"),
            ("DELETE", "/projects/app_1/email/destinations/d-1", "email"),
            ("PUT", "/projects/app_1/email/alias", "email"),
            ("POST", "/projects/app_1/email/domains", "email"),
            (
                "DELETE",
                "/projects/app_1/email/domains/example.com",
                "email",
            ),
            (
                "POST",
                "/projects/app_1/email/domains/example.com/rotate-secret",
                "email",
            ),
            (
                "POST",
                "/projects/app_1/email/domains/example.com/sync",
                "email",
            ),
            ("PUT", "/projects/app_1/flags/FEATURE", "flagship"),
        ] {
            let req = match method {
                "POST" => post(path, Some(&deploy), body()),
                _ => Request::builder()
                    .method(method)
                    .uri(path)
                    .header("authorization", format!("Bearer {deploy}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body().to_string()))
                    .expect("request"),
            };
            let (status, json, _) = roundtrip(router_app(&state), req).await;
            assert_eq!(
                status,
                StatusCode::NOT_IMPLEMENTED,
                "{method} {path}: {json}"
            );
            assert_eq!(json["capability"], capability, "{method} {path}: {json}");
        }
        let (status, json, _) = roundtrip(
            router_app(&state),
            post(
                "/projects/app_1/zero-trust/public-request/bypass",
                Some(&deploy),
                serde_json::json!({"reason": "test"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{json}");
        assert_eq!(json["error"], "no public request", "{json}");
        assert!(json.get("capability").is_none(), "{json}");
    }

    #[tokio::test]
    async fn void_115_original_sources_table_exists() {
        let state = void_test_state().await;
        let table: Option<(String,)> = sqlx::query_as(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'void_original_sources'",
        )
        .fetch_optional(&state.pool)
        .await
        .expect("table probe");
        assert_eq!(
            table.map(|(name,)| name),
            Some("void_original_sources".to_string())
        );
    }
}
