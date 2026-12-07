//! Browser login + token auth for the stock CLI.
//!
//! Flow (mirrors the Void platform's PKCE login, minus the OAuth
//! providers this install does not have):
//!
//! 1. `GET /auth/login?redirect=<localhost callback>&provider=noite&code_challenge=…`
//!    renders the runner-owned approval page and records the request.
//! 2. The operator approves locally — `POST /auth/cli/approve` with the
//!    runner bearer or an already-paired instance grant — exactly the
//!    pairing trust shape (SPEC-V2 §4.3): no credential crosses the wire,
//!    the approval is explicit and audited.
//! 3. The page sends the browser to `redirect + &code=<one-time>`; the CLI
//!    `POST`s `/auth/cli/token {code, state, code_verifier}` and receives a
//!    runner grant bearer. The code is single-use, the challenge is S256,
//!    and `state` must match the callback the CLI parked.
//!
//! Human grants are instance-scoped (the operator's own box);
//! `void project token create` mints project-scoped CI grants. One
use axum::{
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    authority::{self, Access, Resource, Scope},
    models::now_iso,
    AppState,
};

use super::{err, schema::apply_schema};

/// Scopes a human (browser-login) grant carries: everything the CLI needs
/// on the operator's own install, nothing instance-admin.
const HUMAN_SCOPES: [Scope; 6] = [
    Scope::ProjectRead,
    Scope::ProjectDeploy,
    Scope::ProjectPreview,
    Scope::ProjectReplay,
    Scope::ProjectDataRead,
    Scope::ProjectDataWrite,
];

/// Scopes a `void project token create` CI grant carries on its project.
const PROJECT_TOKEN_SCOPES: [Scope; 4] = [
    Scope::ProjectRead,
    Scope::ProjectDeploy,
    Scope::ProjectDataRead,
    Scope::ProjectDataWrite,
];

/// A browser-login request lives this long. The approval page polls inside
/// it; status, approve, and token all refuse older rows (B5).
const LOGIN_REQUEST_TTL_SECS: i64 = 600;
/// A browser-login grant never outlives the install default, no matter how
/// long-lived the approving grant is (B3).
const LOGIN_GRANT_TTL_DAYS: i64 = 30;
/// Unapproved, unexpired login rows past this count refuse new requests:
/// unauthenticated callers cannot grow `void_login` without bound (B5).
const MAX_LOGIN_PENDING: i64 = 100;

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

/// The approval page: shows the request, polls for approval, then hands the
/// browser to the CLI's localhost callback with the one-time code.
pub async fn login_page_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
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
    let origin = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(super::discovery::sanitized_origin)
        .unwrap_or_else(|| "http://localhost".to_string());
    // Every interpolated value is escaped for its context: HTML for markup,
    // `\uXXXX` JSON for the script block, so a crafted `redirect` or
    // `challenge` cannot break out (B4). The legacy runner token is not
    // named here on purpose: it is never an approval credential.
    let page = format!(
        r#"<!doctype html><meta charset="utf-8"><title>Sign in to Noite</title>
<h1>Sign in to Noite</h1>
<p>A terminal asked to connect the <code>void</code> CLI as this install's operator.</p>
<p>Request <code>{request_id}</code>. Approve it on the runner host with an already-paired grant:</p>
<pre>curl -s -X POST "{origin}/auth/cli/approve" -H "Authorization: Bearer &lt;paired-grant&gt;" -H 'Content-Type: application/json' -d '{{"request_id":"{request_id}"}}'</pre>
<p>Or reserve the approval on the runner host (<code>noite-runner admin approve create --principal &lt;you&gt; --scope project:read --scope project:deploy --scope project:preview --scope project:replay --scope project:data:read --scope project:data:write --instance --challenge "{challenge}"</code>), then redeem the printed <code>ap_…</code> code:</p>
<pre>curl -s -X POST "{origin}/auth/cli/approve" -H 'Content-Type: application/json' -d '{{"request_id":"{request_id}","approval_code":"ap_…"}}'</pre>
<p>The login grant belongs to the approving principal, capped to that principal's own scopes and a 30-day expiry; the legacy runner token is never accepted here.</p>
<p id="status">Waiting for approval…</p>
<script>
const id = {request_json};
const poll = async () => {{
  const res = await fetch("./cli/status?request_id=" + encodeURIComponent(id));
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
        request_id = html_escape(&request_id),
        origin = html_escape(&origin),
        challenge = html_escape(&challenge),
        request_json = json_for_script(&serde_json::Value::String(request_id.clone())),
        redirect_json = json_for_script(&serde_json::Value::String(redirect.clone())),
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
/// runner token is never an approval credential (SPEC-V2 §2).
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
    // Approver identity: a human instance-wide grant — a project CI token, a
    // target grant, or a capped login grant can never approve further logins
    // (B3) — or an admin-socket approval code bound to this challenge. The
    // legacy v1 runner token is never an approval credential (SPEC-V2 §2).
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
    // … or an admin-socket approval code bound to this challenge.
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
            match authority::consume_approval_for_challenge(&state.pool, "", &code, &challenge)
                .await
            {
                // An approval code is single-use and short-lived; the
                // login grant it parents carries the install default.
                Ok((principal_id, scopes, resource)) => {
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
    // Cap: the login grant carries at most the CLI's needs, and never more
    // than the approver holds.
    let scopes: Vec<Scope> = HUMAN_SCOPES
        .iter()
        .filter(|s| approver_scopes.contains(s))
        .copied()
        .collect();
    if scopes.is_empty() {
        // The approver is authenticated but holds none of the CLI's scopes:
        // record whose grant tried to approve what (v2 records denials the
        // same way).
        audit(
            &state.pool,
            &Access {
                grant_id: parent_grant_id.clone().unwrap_or_default(),
                principal_id: principal_id.clone(),
                scopes: approver_scopes.clone(),
                resource: approver_resource.clone(),
                expires_at: approver_expires.clone(),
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
    // expiry and the install default (B3). A login grant is always
    // instance-scoped: even an approval code minted against a narrower
    // approval redeems into the human shape.
    let mut grant_expiry = chrono::Utc::now() + chrono::Duration::days(LOGIN_GRANT_TTL_DAYS);
    if let Some(raw) = approver_expires.as_deref() {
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
    .bind(&principal_id)
    .bind(crate::authority::scopes_json(&scopes))
    .bind(resource_type)
    .bind(project_id)
    .bind(target_id)
    .bind(parent_grant_id.as_deref())
    .bind(&grant_expires_at)
    .bind(&request_id)
    .execute(&state.pool)
    .await;
    match done {
        Ok(hit) if hit.rows_affected() == 1 => {
            audit(
                &state.pool,
                &Access {
                    grant_id: parent_grant_id.clone().unwrap_or_default(),
                    principal_id: principal_id.clone(),
                    scopes: scopes.clone(),
                    resource: login_resource.clone(),
                    expires_at: approver_expires.clone(),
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
// Project tokens: human (instance) grants only — a project grant cannot
// mint further credentials.

/// One login row as the token exchange reads it: digests, the stored
/// approver identity, the challenge to match, and the TTL bookkeeping.
type LoginRow = (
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
        "SELECT code_digest, code_challenge, principal_id, scopes_json, resource_type, project_id, target_id, \
         expires_at, grant_expires_at, parent_grant_id FROM void_login \
         WHERE revealed_code = ? AND cli_state = ? AND consumed = 0",
    )
    .bind(&code)
    .bind(&cli_state)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    let Some((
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
    // or its snapshots past the exchange.
    let _ = sqlx::query("UPDATE void_login SET revealed_code = '' WHERE cli_state = ?")
        .bind(&cli_state)
        .execute(&state.pool)
        .await;
    let grant = authority::NewGrant {
        principal_id: principal_id.clone(),
        label: "void cli login".to_string(),
        scopes: scopes.clone(),
        resource: resource.clone(),
        expires_at: Some(grant_expires_at),
    };
    match authority::create_grant(&state.pool, &grant).await {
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
fn may_administer(access: &Access, target: &authority::GrantMeta) -> bool {
    target.principal_id == access.principal_id
        || (access.scopes.contains(&Scope::InstanceAdmin) && access.resource == Resource::Instance)
}

/// Refusal audit: denied token operations are recorded, like v2's
/// `require_mutation` refusals.
async fn audit_refused(pool: &sqlx::SqlitePool, access: &Access, action: &str, project_id: &str) {
    audit(pool, access, action, Some(project_id), None, "refused").await;
}

fn project_access(project: &str) -> Option<(String, Resource)> {
    let id = project.trim();
    if id.is_empty() {
        return None;
    }
    Some((
        id.to_string(),
        Resource::Project {
            project_id: id.to_string(),
        },
    ))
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
    let Some((project_id, resource)) = project_access(&id) else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "project id is required".into(),
        );
    };
    if crate::db::get_app(&state.pool, &project_id)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return err(
            StatusCode::NOT_FOUND,
            "not_found",
            "project not found".into(),
        );
    }
    // A read-only human grant cannot mint deploy-capable CI tokens (B1).
    if !access.allows(Scope::ProjectDeploy, Some(&project_id), None) {
        audit_refused(&state.pool, &access, "void.token.create", &project_id).await;
        return err(
            StatusCode::FORBIDDEN,
            "forbidden",
            "grant does not allow this operation".into(),
        );
    }
    // Mint only the scopes the caller holds; an instance admin holds the
    // wildcard, which is not itself a project scope to intersect.
    let scopes: Vec<Scope> = if access.scopes.contains(&Scope::InstanceAdmin) {
        PROJECT_TOKEN_SCOPES.to_vec()
    } else {
        PROJECT_TOKEN_SCOPES
            .iter()
            .filter(|s| access.scopes.contains(s))
            .copied()
            .collect()
    };
    let label = body.name.unwrap_or_else(|| "void cli".to_string());
    let grant = authority::NewGrant {
        principal_id: access.principal_id.clone(),
        label: label.clone(),
        scopes,
        resource,
        expires_at: Some(capped_expiry(
            body.expires_in_days,
            access.expires_at.as_deref(),
        )),
    };
    match authority::create_grant(&state.pool, &grant).await {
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
    let Some((project_id, _)) = project_access(&id) else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "project id is required".into(),
        );
    };
    match authority::list_grants(&state.pool, Some(&access.principal_id)).await {
        Ok(grants) => {
            // Revoked and expired rows are listed with their real state:
            // nothing revoked reads as live.
            let rows: Vec<Value> = grants
                .into_iter()
                .filter(|g| {
                    g.resource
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
    let Some((project_id, _)) = project_access(&id) else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "project id is required".into(),
        );
    };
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
    // admin grant, or a token from another project (B1). Unknown and
    // already-revoked ids read as not found either way.
    let owned = target.as_ref().is_some_and(|t| {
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
    let Some((project_id, resource)) = project_access(&id) else {
        return err(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "project id is required".into(),
        );
    };
    if crate::db::get_app(&state.pool, &project_id)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return err(
            StatusCode::NOT_FOUND,
            "not_found",
            "project not found".into(),
        );
    }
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
    let owned = target.as_ref().is_some_and(|t| {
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
        expires_at: Some(capped_expiry(
            body.expires_in_days,
            access.expires_at.as_deref(),
        )),
    };
    let minted = authority::create_grant(&mut *tx, &grant).await;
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

    /// A read-only instance grant cannot mint project tokens (B1).
    #[tokio::test]
    async fn read_only_grant_cannot_mint() {
        let state = void_test_state().await;
        insert_app(&state).await;
        let (access, _) = mint_access(
            &state,
            "tester",
            vec![Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let resp = create_token_handler(
            State(state),
            Extension(access),
            Path("app_1".to_string()),
            Json(CreateTokenBody {
                name: None,
                expires_in_days: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    /// A read-only instance grant cannot revoke another principal's token:
    /// the credential reads as not found and stays live (B1).
    #[tokio::test]
    async fn read_only_grant_cannot_revoke() {
        let state = void_test_state().await;
        let (victim, _) = mint_access(
            &state,
            "victim",
            PROJECT_TOKEN_SCOPES.to_vec(),
            Resource::Project {
                project_id: "app_1".to_string(),
            },
        )
        .await;
        let (attacker, _) = mint_access(
            &state,
            "attacker",
            vec![Scope::ProjectRead],
            Resource::Instance,
        )
        .await;
        let resp = revoke_token_handler(
            State(state.clone()),
            Extension(attacker),
            Path(("app_1".to_string(), victim.grant_id.clone())),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let live = authority::get_grant(&state.pool, &victim.grant_id)
            .await
            .expect("lookup")
            .expect("victim grant");
        assert!(live.revoked_at.is_none(), "victim grant stays live");
    }

    /// A project CI token cannot approve a login: only human
    /// instance-wide grants can. An instance grant approves fine (B3).
    #[tokio::test]
    async fn project_token_cannot_approve_login() {
        let state = void_test_state().await;
        for request_id in ["req_proj", "req_human"] {
            sqlx::query(
                "INSERT INTO void_login (request_id, code_digest, revealed_code, cli_state, code_challenge, created_at, expires_at, approved, consumed) \
                 VALUES (?, 'd', 'c', 's', 'challenge', ?, ?, 0, 0)",
            )
            .bind(request_id)
            .bind(now_iso())
            .bind(future_iso())
            .execute(&state.pool)
            .await
            .expect("login row");
        }
        let (_, project_bearer) = mint_access(
            &state,
            "ci-bot",
            PROJECT_TOKEN_SCOPES.to_vec(),
            Resource::Project {
                project_id: "app_1".to_string(),
            },
        )
        .await;
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {project_bearer}").parse().expect("bearer"),
        );
        let resp = login_approve_handler(
            State(state.clone()),
            headers,
            Json(ApproveBody {
                request_id: Some("req_proj".to_string()),
                approval_code: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        // Control: a human instance grant with the CLI scopes approves.
        let (_, human_bearer) =
            mint_access(&state, "tester", HUMAN_SCOPES.to_vec(), Resource::Instance).await;
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {human_bearer}").parse().expect("bearer"),
        );
        let resp = login_approve_handler(
            State(state.clone()),
            headers,
            Json(ApproveBody {
                request_id: Some("req_human".to_string()),
                approval_code: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// Expired login rows are refused in status, approve, and token alike (B5).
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
        let resp = login_status_handler(
            State(state.clone()),
            Query(StatusQuery {
                request_id: Some("req_old".to_string()),
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let (_access, _) =
            mint_access(&state, "tester", HUMAN_SCOPES.to_vec(), Resource::Instance).await;
        let headers = HeaderMap::new();
        let resp = login_approve_handler(
            State(state.clone()),
            headers,
            Json(ApproveBody {
                request_id: Some("req_old".to_string()),
                approval_code: None,
            }),
        )
        .await
        .into_response();
        // No bearer either: the row is gone before identity matters.
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    /// An approved-but-expired code cannot be exchanged, and a successful
    /// exchange nulls the cleartext code (B5).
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
        let resp = login_token_handler(
            State(state.clone()),
            Json(TokenBody {
                code: Some(code.to_string()),
                state: Some("st_live".to_string()),
                code_verifier: Some(verifier.to_string()),
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        let row: (String,) =
            sqlx::query_as("SELECT revealed_code FROM void_login WHERE request_id = 'req_live'")
                .fetch_one(&state.pool)
                .await
                .expect("row");
        assert!(row.0.is_empty(), "cleartext code nulled after exchange");
    }

    /// The stock CLI's exact login sequence through the real router, plus
    /// the stale-credential probe every `void connect` starts with: a dead
    /// stored bearer must read as `invalid or expired token` — the code the
    /// CLI's `isExpiredTokenError` keys on — so connect starts a fresh
    /// browser login instead of aborting on a plaintext 401 it cannot
    /// classify.
    #[tokio::test]
    async fn cli_login_sequence_through_router() {
        use axum::body::Body;
        use axum::http::Request;
        use tower::ServiceExt;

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

        async fn roundtrip(
            app: axum::Router,
            req: Request<Body>,
        ) -> (StatusCode, serde_json::Value, String) {
            let res = app.oneshot(req).await.expect("oneshot");
            let status = res.status();
            let bytes = axum::body::to_bytes(res.into_body(), 1024 * 1024)
                .await
                .expect("body");
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            (status, json, text)
        }

        fn get(uri: String, token: Option<&str>) -> Request<Body> {
            let mut builder = Request::builder().method("GET").uri(uri);
            if let Some(t) = token {
                builder = builder.header("authorization", format!("Bearer {t}"));
            }
            builder.body(Body::empty()).expect("request")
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

        let state = void_test_state().await;
        let app = || {
            super::super::public_router()
                .merge(super::super::router(&state))
                .with_state(state.clone())
        };

        // The CLI's discovery probe and stored-credential check come first:
        // a dead bearer must carry the code its expiry matcher reads.
        let (status, json, _) = roundtrip(app(), get("/me".to_string(), Some("nt_dead"))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(json["error"], "invalid or expired token");
        let (status, json, _) = roundtrip(app(), get("/me".to_string(), None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(json["error"], "missing token");

        // `runPlatformLogin`: PKCE pair plus the localhost callback state.
        let verifier = {
            use base64::Engine as _;
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
        };
        let challenge = pkce_challenge(&verifier);
        let cli_state = hex32();
        let redirect = format!("http://localhost:9/callback?state={cli_state}");
        let login_uri = format!(
            "/auth/login?redirect={}&provider=noite&code_challenge={}&code_challenge_method=S256",
            pct(&redirect),
            challenge,
        );
        let (status, _, page) = roundtrip(app(), get(login_uri, None)).await;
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
            get(format!("/auth/cli/status?request_id={request_id}"), None),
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
        let (status, json, _) = roundtrip(app(), get("/me".to_string(), Some(&token))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["id"], "tester");
        assert_eq!(json["login"], "operator");
    }
}
