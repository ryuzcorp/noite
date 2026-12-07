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
/// callback `state` the token exchange must echo.
fn localhost_callback_state(redirect: &str) -> Option<String> {
    let rest = redirect.strip_prefix("http://")?;
    let host = rest.split(['/', '?']).next().unwrap_or("");
    // Strip one trailing :port (bracketed v6 keeps its colons).
    let host_only = if host.starts_with('[') {
        host.split(']')
            .next()
            .unwrap_or("")
            .strip_prefix('[')
            .unwrap_or("")
    } else {
        host.split(':').next().unwrap_or("")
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
    outcome: &str,
) {
    let entry = authority::AuditEntry {
        actor_id: access.principal_id.clone(),
        grant_id: access.grant_id.clone(),
        action: action.to_string(),
        project_id: project_id.map(str::to_string),
        target_id: None,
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
    if method != "S256" || challenge.is_empty() || challenge.len() > 128 {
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
    let request_id = format!("vlr_{}", hex32());
    let code = hex32();
    let now = now_iso();
    // The clear code is stored until first reveal so the approval page can
    // complete the redirect; the digest gates the exchange and the row is
    // consumed single-use either way. A leaked code is useless without the
    // CLI's PKCE verifier.
    if let Err(e) = sqlx::query(
        "INSERT INTO void_login (request_id, code_digest, revealed_code, cli_state, code_challenge, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&request_id)
    .bind(digest(&code))
    .bind(&code)
    .bind(&cli_state)
    .bind(&challenge)
    .bind(&now)
    .execute(&state.pool)
    .await
    {
        tracing::error!(error = %e, "void login record failed");
        return err(StatusCode::SERVICE_UNAVAILABLE, "temporarily_unavailable", "authority unavailable".into());
    }
    let origin = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(super::discovery::request_origin)
        .unwrap_or_default();
    let page = format!(
        r#"<!doctype html><meta charset="utf-8"><title>Sign in to Noite</title>
<h1>Sign in to Noite</h1>
<p>A terminal asked to connect the <code>void</code> CLI as this install's operator.</p>
<p>Request <code>{request_id}</code>. Approve it locally with the runner credential:</p>
<pre>curl -s -X POST "{origin}/auth/cli/approve" -H "Authorization: Bearer $RUNNER_TOKEN" -H 'Content-Type: application/json' -d '{{"request_id":"{request_id}"}}'</pre>
<p>Reserve the approval on the runner host (<code>noite-runner admin approve create --principal &lt;you&gt; --scope project:read --scope project:deploy --scope project:preview --scope project:replay --scope project:data:read --scope project:data:write --instance --challenge "{challenge}"</code>), then redeem the printed <code>ap_…</code> code — or approve directly with an already-paired grant:</p>
<pre>curl -s -X POST "{origin}/auth/cli/approve" -H 'Content-Type: application/json' -d '{{"request_id":"{request_id}","approval_code":"ap_…"}}'</pre>
<p>The login grant belongs to the approving principal, capped to that principal's own scopes; the legacy runner token is never accepted here.</p>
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
        request_json = serde_json::to_string(&request_id).unwrap_or_default(),
        redirect_json = serde_json::to_string(&redirect).unwrap_or_default(),
    );
    (StatusCode::OK, Html(page)).into_response()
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
    let row: Option<(i64, Option<String>)> = sqlx::query_as(
        "SELECT approved, revealed_code FROM void_login WHERE request_id = ? AND consumed = 0",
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
        Some((approved, revealed)) => (
            StatusCode::OK,
            Json(LoginStatus {
                approved: approved != 0,
                code: if approved != 0 { revealed } else { None },
            }),
        )
            .into_response(),
    }
}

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
    let row: Option<(String,)> = sqlx::query_as(
        "SELECT code_challenge FROM void_login WHERE request_id = ? AND consumed = 0 AND approved = 0",
    )
    .bind(&request_id)
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    let Some((challenge,)) = row else {
        return err(
            StatusCode::NOT_FOUND,
            "invalid_grant",
            "unknown or already-approved login request".into(),
        );
    };
    // Approver identity: an existing grant …
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("")
        .to_string();
    let granted = authority::authenticate(&state.pool, &bearer)
        .await
        .ok()
        .flatten();
    // … or an admin-socket approval code bound to this challenge.
    let approver: Option<(String, Vec<Scope>, Resource)> = match granted {
        Some(access) => Some((access.principal_id, access.scopes, access.resource)),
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
                Ok(approver) => Some(approver),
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
    let Some((principal_id, approver_scopes, resource)) = approver else {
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
        return err(
            StatusCode::FORBIDDEN,
            "forbidden",
            "approver holds none of the CLI's scopes".into(),
        );
    }
    let (resource_type, project_id, target_id) = resource.parts();
    let done = sqlx::query(
        "UPDATE void_login SET principal_id = ?, scopes_json = ?, resource_type = ?, project_id = ?, target_id = ?, approved = 1 \
         WHERE request_id = ? AND consumed = 0 AND approved = 0",
    )
    .bind(&principal_id)
    .bind(crate::authority::scopes_json(&scopes))
    .bind(resource_type)
    .bind(project_id)
    .bind(target_id)
    .bind(&request_id)
    .execute(&state.pool)
    .await;
    match done {
        Ok(hit) if hit.rows_affected() == 1 => {
            audit(
                &state.pool,
                &Access {
                    grant_id: String::new(),
                    principal_id: principal_id.clone(),
                    scopes: scopes.clone(),
                    resource: resource.clone(),
                },
                "void.login.approve",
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
/// approver identity, and the challenge to match.
type LoginRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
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
        "SELECT code_digest, code_challenge, principal_id, scopes_json, resource_type, project_id, target_id FROM void_login \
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
    // for it — never for a shared identity.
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
    let grant = authority::NewGrant {
        principal_id: principal_id.clone(),
        label: "void cli login".to_string(),
        scopes: scopes.clone(),
        resource,
        expires_at: None,
    };
    match authority::create_grant(&state.pool, &grant).await {
        Ok((_, token)) => {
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
/// mint further credentials.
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

fn default_expiry_days(days: Option<i64>) -> chrono::DateTime<chrono::Utc> {
    let days = days.filter(|d| *d > 0).unwrap_or(365);
    chrono::Utc::now() + chrono::Duration::days(days)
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
    let label = body.name.unwrap_or_else(|| "void cli".to_string());
    let grant = authority::NewGrant {
        principal_id: access.principal_id.clone(),
        label: label.clone(),
        scopes: PROJECT_TOKEN_SCOPES.to_vec(),
        resource,
        expires_at: Some(
            default_expiry_days(body.expires_in_days)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        ),
    };
    match authority::create_grant(&state.pool, &grant).await {
        Ok((meta, token)) => {
            audit(
                &state.pool,
                &access,
                "void.token.create",
                Some(&project_id),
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
                        "revokedAt": null,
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
    match authority::revoke_grant(&state.pool, credential_id.trim()).await {
        Ok(true) => {
            audit(
                &state.pool,
                &access,
                "void.token.revoke",
                Some(id.trim()),
                "ok",
            )
            .await;
            (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response()
        }
        Ok(false) => err(
            StatusCode::NOT_FOUND,
            "not_found",
            "credential not found".into(),
        ),
        Err(e) => {
            tracing::error!(error = %e, "void token revoke failed");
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
    let label = authority::list_grants(&state.pool, Some(&access.principal_id))
        .await
        .map(|grants| {
            grants
                .into_iter()
                .find(|g| g.id == credential_id.trim())
                .map(|g| g.label)
        })
        .unwrap_or(None)
        .unwrap_or_else(|| "void cli".to_string());
    let _ = authority::revoke_grant(&state.pool, credential_id.trim()).await;
    let grant = authority::NewGrant {
        principal_id: access.principal_id.clone(),
        label,
        scopes: PROJECT_TOKEN_SCOPES.to_vec(),
        resource,
        expires_at: Some(
            default_expiry_days(body.expires_in_days)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        ),
    };
    match authority::create_grant(&state.pool, &grant).await {
        Ok((meta, token)) => {
            audit(
                &state.pool,
                &access,
                "void.token.renew",
                Some(&project_id),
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
            tracing::error!(error = %e, "void token renew failed");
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
}
