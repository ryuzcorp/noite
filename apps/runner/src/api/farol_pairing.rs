//! Browser-direct OAuth 2.0 pairing (stack spec §4.3).
//!
//! The optional cloud dashboard (`app.noite.now`) never proxies runner
//! traffic: its browser talks straight to the runner's public API. Pairing
//! hands that browser a revocable, user-scoped grant without ever giving the
//! platform side a standing credential, a user secret, or application data.
//!
//! ## Local approval UX (no platform proxy, no fake redirects)
//!
//! 1. The browser generates a PKCE verifier (`verifier`, 43..=128 RFC 7636
//!    chars), its S256 `code_challenge`, and a random `state` it keeps for
//!    itself (dashboard-side CSRF binding only — `state` never reaches the
//!    runner).
//! 2. The operator approves that exact challenge over the mode-0600 Unix
//!    admin socket, pinning the exact scope and resource the browser grant
//!    will carry:
//!
//!    ```text
//!    noite-runner admin approve create --principal <id> \
//!      --scope project:read [--scope …] [--project <id>] \
//!      [--ttl-secs <n>] --challenge <code_challenge>
//!    ```
//!
//!    The socket prints a one-use code (`ap_…`); the operator relays it to
//!    the browser out of band (copy-paste). The challenge, scope, and
//!    resource are fixed at this step — redemption cannot widen them.
//! 3. The browser exchanges the code for its grant directly with the runner:
//!    `POST /api/v1/pairing/token` with
//!    `{ "grant_type": "authorization_code", "code", "code_verifier" }` as
//!    JSON. There is no authorization redirect: a `redirect_uri` is refused,
//!    and the code/verifier travel in the POST body only, never the URL.
//! 4. Unpairing is `POST /api/v1/pairing/revoke` with the pairing grant itself;
//!    it revokes exactly the caller's grant. Revocation is enforced
//!    synchronously on every request, including offline.
//!
//! ## Mounting contract (parent-owned, not done here)
//!
//! - `router()` (the token endpoint) MUST be mounted **outside** the bearer
//!   middleware — the browser has no grant yet — but **inside** the central
//!   exact-origin CORS/`check_origin` layers, so only allowlisted dashboard
//!   origins can call it. This module adds no CORS of its own: served bare,
//!   its responses carry no `Access-Control-Allow-Origin` at all.
//! - `authenticated_router()` (revoke) MUST be mounted **inside** the
//!   scoped-grant middleware, where `Extension<Access>` is present.
//!
//! ## Security properties
//!
//! - Standardized OAuth 2.0 errors only (`invalid_request`,
//!   `invalid_grant`, `unsupported_grant_type`, `temporarily_unavailable`):
//!   every credential failure — unknown, expired, consumed,
//!   or verifier-mismatched code — reads as one uniform `invalid_grant`.
//! - Bounded input: an 8 KiB body cap plus per-field length caps. Codes and
//!   verifiers are never logged, never appear in a URL or a response, and
//!   every response here carries `Cache-Control: no-store`.

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Extension, Json, Router,
};
use serde::{Deserialize, Serialize};

use crate::authority::{self, AuditEntry};
use crate::AppState;

/// Anonymous actor for the public token endpoint. The browser has no
/// authenticated identity yet, and an empty actor tells authority to skip
/// refusal audits — otherwise anyone with the URL could grow the audit log
/// with bad codes. On success, authority attributes the actually identified
/// principal from the minted grant (see `consume_approval`).
const ANONYMOUS_ACTOR: &str = "";

/// Per-field length cap. Codes are `ap_` + 32 hex chars and verifiers are at
/// most 128 chars; anything longer is malformed, full stop.
const MAX_FIELD_CHARS: usize = 512;

/// Smallest body cap that fits the token exchange with room to spare; the
/// only fields are three short strings.
const MAX_BODY_BYTES: usize = 8 * 1024;

/// `POST /api/v1/pairing/token` (public). Parent mounts this outside the bearer
/// middleware but inside the central exact-origin layers.
pub fn router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route("/pairing/token", post(token_handler))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
}

/// `POST /api/v1/pairing/revoke` (authenticated). Parent mounts this inside the
/// scoped-grant middleware, where `Extension<Access>` is present.
pub fn authenticated_router() -> Router<AppState> {
    use super::farol::FarolRouteExt;
    Router::new()
        .farol_route("/pairing/revoke", post(revoke_handler))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
}

/// OpenAPI surface of this module, for the parent to nest next to
/// `ProjectApi`. The shared `grant` security scheme and error responses stay
/// parent-owned. Dead until the parent mounts it (central mounting is
/// parent-owned).
#[derive(utoipa::OpenApi)]
#[openapi(
    paths(token_handler, revoke_handler),
    components(schemas(TokenRequest, TokenResponse, RevokeResponse, OAuthError))
)]
pub(super) struct PairingApi;

/// Token request body. Every field is optional at the serde layer so a
/// missing field answers with a standardized OAuth `invalid_request`
/// instead of the framework's generic rejection shape.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
struct TokenRequest {
    #[serde(default)]
    grant_type: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    code_verifier: Option<String>,
    /// Always refused when non-empty: this flow is redirectless by design
    /// (stack spec §4.3 has no authorization redirect to bind to).
    #[serde(default)]
    redirect_uri: Option<String>,
}

/// Token success body. The bearer appears here exactly once; only its
/// SHA-256 digest is ever stored.
#[derive(Debug, Serialize, utoipa::ToSchema)]
struct TokenResponse {
    access_token: String,
    token_type: String,
    /// Space-joined scope wire names (`project:read …`).
    scope: String,
    grant_id: String,
    principal_id: String,
    expires_at: Option<String>,
}

/// Revoke success body. Idempotent: revoking an already-revoked grant still
/// answers revoked, since the goal state holds either way.
#[derive(Debug, Serialize, utoipa::ToSchema)]
struct RevokeResponse {
    revoked: bool,
    grant_id: String,
}

/// Standardized OAuth 2.0 error body (RFC 6749 §5.2). Descriptions are fixed
/// generic strings — they never echo the code, the verifier, or internals.
#[derive(Debug, Serialize, utoipa::ToSchema)]
struct OAuthError {
    error: &'static str,
    error_description: &'static str,
}

/// One OAuth error response, always `Cache-Control: no-store` so an error
/// carrying no secret still never lands in a cache.
fn oauth(status: StatusCode, error: &'static str, description: &'static str) -> Response {
    let mut res = (
        status,
        Json(OAuthError {
            error,
            error_description: description,
        }),
    )
        .into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res.headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    res
}

/// `no-store` on a success response carrying (or following) a bearer.
fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res.headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    res
}

#[utoipa::path(
    post,
    path = "/api/v1/pairing/token",
    request_body = TokenRequest,
    responses(
        (status = 200, description = "Pairing grant minted; bearer shown once", body = TokenResponse),
        (status = 400, description = "Malformed request or bad/used/expired code", body = OAuthError),
        (status = 503, description = "Runner authority unavailable", body = OAuthError)
    ),
    security(())
)]
async fn token_handler(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("application/json")
        });
    if !is_json {
        return oauth(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Token requests must use application/json",
        );
    }
    let req: TokenRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => {
            return oauth(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Malformed token request",
            );
        }
    };
    match req.grant_type.as_deref() {
        Some("authorization_code") => {}
        Some(_) => {
            return oauth(
                StatusCode::BAD_REQUEST,
                "unsupported_grant_type",
                "Only authorization_code is supported",
            );
        }
        None => {
            return oauth(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "grant_type is required",
            );
        }
    }
    if req.redirect_uri.as_deref().is_some_and(|u| !u.is_empty()) {
        return oauth(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "This flow uses no redirects",
        );
    }
    let code = match req.code {
        Some(code) if !code.is_empty() && code.len() <= MAX_FIELD_CHARS => code,
        _ => {
            return oauth(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "code is required",
            );
        }
    };
    let verifier = match req.code_verifier {
        Some(verifier) if !verifier.is_empty() && verifier.len() <= MAX_FIELD_CHARS => verifier,
        _ => {
            return oauth(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "code_verifier is required",
            );
        }
    };
    // The code/verifier below are secrets: they are passed by value, never
    // logged, and never reflected in any response.
    match authority::admin::redeem_approval(
        &state.pool,
        ANONYMOUS_ACTOR,
        &code,
        Some(verifier.as_str()),
    )
    .await
    {
        Ok((meta, bearer)) => {
            // The pairing grant and its audit rows just committed inside
            // authority: schedule a state sync so the new rows replicate.
            state.state_sync.mark_dirty();
            let scope = meta
                .scopes
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            no_store(
                (
                    StatusCode::OK,
                    Json(TokenResponse {
                        access_token: bearer,
                        token_type: "Bearer".to_string(),
                        scope,
                        grant_id: meta.id,
                        principal_id: meta.principal_id,
                        expires_at: meta.expires_at,
                    }),
                )
                    .into_response(),
            )
        }
        // Uniform invalid grant: unknown, expired, consumed, and
        // verifier-mismatched codes are indistinguishable by design.
        Err(authority::ConsumeError::Db(e)) => {
            tracing::error!(error = %format!("{e:#}"), "farol_pairing: token redemption unavailable");
            oauth(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "Runner authority unavailable",
            )
        }
        Err(_) => oauth(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "Authorization code is invalid, expired, or already used",
        ),
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/pairing/revoke",
    responses(
        (status = 200, description = "Calling grant revoked", body = RevokeResponse),
        (status = 401, description = "No live pairing grant", body = OAuthError),
        (status = 503, description = "Runner authority unavailable", body = OAuthError)
    ),
    security(("grant" = []))
)]
async fn revoke_handler(
    State(state): State<AppState>,
    access: Option<Extension<authority::Access>>,
) -> Response {
    let Some(Extension(access)) = access else {
        let mut res = oauth(
            StatusCode::UNAUTHORIZED,
            "invalid_token",
            "Valid runner grant required",
        );
        res.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"noite\""),
        );
        return res;
    };
    // Same writer fence as every other state mutation in this process, then
    // a managed `BEGIN IMMEDIATE` transaction: the revoke and its audit row
    // commit together, so unpairing is never half-recorded, even under
    // concurrency. The transaction rolls back on drop — including async
    // cancellation — so there is no half-committed path and no raw
    // BEGIN/COMMIT strings here. (This only schedules a state sync; a
    // restore keeps its own backup freshness/reissue fence.)
    let _guard = authority::ADMIN_MUTATE.lock().await;
    let mut tx = match authority::begin_immediate(&state.pool).await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "farol_pairing: revoke could not open writer");
            return oauth(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "Runner authority unavailable",
            );
        }
    };
    let outcome: Result<bool, sqlx::Error> = async {
        let changed = authority::revoke_grant(&mut *tx, &access.grant_id).await?;
        if changed {
            authority::write_audit(
                &mut *tx,
                &AuditEntry {
                    actor_id: access.principal_id.clone(),
                    grant_id: access.grant_id.clone(),
                    action: "grant.revoke".to_string(),
                    scopes: access.scopes.clone(),
                    project_id: access.resource.parts().1.map(|s| s.to_string()),
                    target_id: access.resource.parts().2.map(|s| s.to_string()),
                    sha: None,
                    outcome: "ok".to_string(),
                },
            )
            .await?;
        }
        Ok(changed)
    }
    .await;
    match outcome {
        Ok(_changed) => match tx.commit().await {
            // A failed commit rolls the transaction back on drop, same as
            // the error path below: never half-recorded, even if the task
            // is cancelled while awaiting the commit.
            Ok(()) => {
                // Committed: schedule a state sync so the revocation replicates.
                state.state_sync.mark_dirty();
                no_store(
                    (
                        StatusCode::OK,
                        Json(RevokeResponse {
                            revoked: true,
                            grant_id: access.grant_id.clone(),
                        }),
                    )
                        .into_response(),
                )
            }
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "farol_pairing: revoke commit failed");
                oauth(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "temporarily_unavailable",
                    "Runner authority unavailable",
                )
            }
        },
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "farol_pairing: revoke failed");
            oauth(
                StatusCode::SERVICE_UNAVAILABLE,
                "temporarily_unavailable",
                "Runner authority unavailable",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::Harness;
    use crate::authority::{Resource, Scope};
    use crate::models::now_iso;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    /// RFC 7636 appendix B example verifier (43 chars, valid alphabet).
    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";

    async fn operator(h: &Harness) -> String {
        let now = now_iso();
        sqlx::query(
            "INSERT INTO principal (id, kind, display, created_at) VALUES ('op', 'operator', 'op', ?)",
        )
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .expect("principal");
        "op".to_string()
    }

    async fn approval(h: &Harness, scopes: Vec<Scope>, resource: Resource) -> (String, String) {
        let challenge = authority::approve::pkce_challenge(VERIFIER);
        let code = authority::create_approval(
            &h.state.pool,
            &authority::NewApproval {
                principal_id: operator(h).await,
                scopes,
                resource,
                ttl_secs: 600,
                grant_ttl_secs: crate::authority::approve::DEFAULT_PAIRING_GRANT_TTL_SECS,
            },
            &challenge,
        )
        .await
        .expect("approval");
        (code, VERIFIER.to_string())
    }

    fn token_body(code: &str, verifier: &str) -> serde_json::Value {
        serde_json::json!({
            "grant_type": "authorization_code",
            "code": code,
            "code_verifier": verifier,
        })
    }

    async fn post_token(
        h: &Harness,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value, HeaderMap) {
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/pairing/token")
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .expect("request");
        let res = router()
            .with_state(h.state.clone())
            .oneshot(req)
            .await
            .expect("router call");
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).expect("json"),
            headers,
        )
    }

    fn no_store(headers: &HeaderMap) {
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .map(|v| v.to_str().unwrap()),
            Some("no-store"),
            "pairing responses must never be cached"
        );
    }

    #[tokio::test]
    async fn token_redeems_exact_challenge() {
        let h = Harness::new().await;
        let (code, verifier) = approval(&h, vec![Scope::ProjectRead], Resource::Instance).await;
        let (status, body, headers) = post_token(&h, token_body(&code, &verifier)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        no_store(&headers);
        assert_eq!(body["token_type"], "Bearer");
        assert_eq!(body["scope"], "project:read");
        assert_eq!(body["principal_id"], "op");
        assert!(body["grant_id"].as_str().is_some_and(|s| !s.is_empty()));
        let bearer = body["access_token"].as_str().expect("bearer");
        // The minted bearer authenticates from here on.
        let access = authority::authenticate(&h.state.pool, bearer)
            .await
            .expect("lookup")
            .expect("live grant");
        assert_eq!(access.principal_id, "op");
        h.finish().await;
    }

    #[tokio::test]
    async fn wrong_verifier_and_unknown_code_are_uniform_invalid_grant() {
        let h = Harness::new().await;
        let (code, _) = approval(&h, vec![Scope::ProjectRead], Resource::Instance).await;
        // The public endpoint redeems anonymously: rejected codes must not
        // grow the durable audit trail, however often they are tried.
        let audit_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
            .fetch_one(&h.state.pool)
            .await
            .expect("audit count");
        let (wrong_status, wrong_body, wrong_headers) = post_token(
            &h,
            token_body(&code, "0BjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        )
        .await;
        let (unknown_status, unknown_body, _) = post_token(
            &h,
            token_body("ap_deadbeefdeadbeefdeadbeefdeadbeef", VERIFIER),
        )
        .await;
        for (status, body, headers) in [
            (wrong_status, &wrong_body, &wrong_headers),
            (unknown_status, &unknown_body, &wrong_headers),
        ] {
            assert_eq!(status, StatusCode::BAD_REQUEST);
            no_store(headers);
            // No secret reflection: the bodies must not echo the code.
            let raw = body.to_string();
            assert!(!raw.contains(&code));
            assert!(!raw.contains(VERIFIER));
        }
        assert_eq!(
            wrong_body, unknown_body,
            "credential failures must be uniform"
        );
        assert_eq!(wrong_body["error"], "invalid_grant");
        let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
            .fetch_one(&h.state.pool)
            .await
            .expect("audit count");
        assert_eq!(audit_rows, after, "rejected redemptions must not audit");
        h.finish().await;
    }

    #[tokio::test]
    async fn two_concurrent_redemptions_mint_exactly_one_grant() {
        let h = Harness::new().await;
        let (code, verifier) = approval(&h, vec![Scope::ProjectRead], Resource::Instance).await;
        let call = |h: &Harness| {
            let router = router().with_state(h.state.clone());
            let raw = token_body(&code, &verifier).to_string();
            async move {
                let req = Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/pairing/token")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(raw))
                    .expect("request");
                let res = router.oneshot(req).await.expect("router call");
                let status = res.status();
                let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
                    .await
                    .expect("body");
                (
                    status,
                    serde_json::from_slice::<serde_json::Value>(&bytes).expect("json"),
                )
            }
        };
        let (first, second) = tokio::join!(call(&h), call(&h));
        let mut statuses = [first.0, second.0];
        statuses.sort();
        assert_eq!(statuses, [StatusCode::OK, StatusCode::BAD_REQUEST]);
        let (ok_body, err_body) = if first.0 == StatusCode::OK {
            (first.1, second.1)
        } else {
            (second.1, first.1)
        };
        assert_eq!(err_body["error"], "invalid_grant");
        assert!(ok_body["access_token"].as_str().is_some());
        h.finish().await;
    }

    #[tokio::test]
    async fn malformed_requests_are_invalid_request() {
        let h = Harness::new().await;
        let (code, verifier) = approval(&h, vec![Scope::ProjectRead], Resource::Instance).await;
        // Wrong grant type, missing fields, redirect smuggling, oversize input.
        let oversize = "x".repeat(MAX_FIELD_CHARS + 1);
        let cases = [
            serde_json::json!({"grant_type": "client_credentials", "code": code, "code_verifier": verifier}),
            serde_json::json!({"grant_type": "authorization_code", "code_verifier": verifier}),
            serde_json::json!({"grant_type": "authorization_code", "code": code}),
            serde_json::json!({"grant_type": "authorization_code", "code": code, "code_verifier": verifier, "redirect_uri": "https://app.noite.now/cb"}),
            serde_json::json!({"grant_type": "authorization_code", "code": oversize, "code_verifier": verifier}),
            serde_json::json!({"grant_type": "authorization_code"}),
        ];
        for body in cases {
            let (status, json, _) = post_token(&h, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{json}");
            assert!(
                json["error"] == "invalid_request" || json["error"] == "unsupported_grant_type",
                "{json}"
            );
        }
        // The untouched code still redeems afterwards: malformed attempts
        // never consume it.
        let (status, body, _) = post_token(&h, token_body(&code, &verifier)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        h.finish().await;
    }

    #[tokio::test]
    async fn bare_router_emits_no_cors_of_its_own() {
        // Origin trust is enforced centrally by the parent's exact-allowlist
        // CORS/`check_origin` layers. This pins the other half of that
        // contract: this module adds no permissive CORS itself, so there is
        // no second allow-policy an attacker could negotiate.
        let h = Harness::new().await;
        let (code, verifier) = approval(&h, vec![Scope::ProjectRead], Resource::Instance).await;
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/pairing/token")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ORIGIN, "https://evil.example")
            .body(axum::body::Body::from(
                token_body(&code, &verifier).to_string(),
            ))
            .expect("request");
        let res = router()
            .with_state(h.state.clone())
            .oneshot(req)
            .await
            .expect("router call");
        assert_eq!(res.status(), StatusCode::OK);
        assert!(
            !res.headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            "no ACAO without the central middleware"
        );
        h.finish().await;
    }

    #[tokio::test]
    async fn revoke_drops_the_calling_grant_atomically() {
        let h = Harness::new().await;
        let (code, verifier) = approval(&h, vec![Scope::ProjectRead], Resource::Instance).await;
        let (status, body, _) = post_token(&h, token_body(&code, &verifier)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let bearer = body["access_token"].as_str().expect("bearer").to_string();
        let grant_id = body["grant_id"].as_str().expect("grant").to_string();
        let access = authority::authenticate(&h.state.pool, &bearer)
            .await
            .expect("lookup")
            .expect("live grant");
        let authed = authenticated_router()
            .layer(Extension(access))
            .with_state(h.state.clone());
        let revoke = || {
            let router = authed.clone();
            async move {
                let req = Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/pairing/revoke")
                    .body(axum::body::Body::empty())
                    .expect("request");
                let res = router.oneshot(req).await.expect("router call");
                let status = res.status();
                let headers = res.headers().clone();
                let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
                    .await
                    .expect("body");
                (
                    status,
                    serde_json::from_slice::<serde_json::Value>(&bytes).expect("json"),
                    headers,
                )
            }
        };
        let (status, body, headers) = revoke().await;
        assert_eq!(status, StatusCode::OK, "{body}");
        no_store(&headers);
        assert_eq!(
            body,
            serde_json::json!({"revoked": true, "grant_id": grant_id})
        );
        // The bearer is dead on the very next request, and the revoke was
        // audited atomically with the row update.
        assert!(authority::authenticate(&h.state.pool, &bearer)
            .await
            .expect("lookup")
            .is_none());
        let (action, outcome): (String, String) = sqlx::query_as(
            "SELECT action, outcome FROM audit_log WHERE grant_id = ? ORDER BY id DESC LIMIT 1",
        )
        .bind(&grant_id)
        .fetch_one(&h.state.pool)
        .await
        .expect("audit");
        assert_eq!((action.as_str(), outcome.as_str()), ("grant.revoke", "ok"));
        // Idempotent: revoking again still answers revoked.
        let (status, body, _) = revoke().await;
        assert_eq!(status, StatusCode::OK, "{body}");
        h.finish().await;
    }

    #[tokio::test]
    async fn revoke_audit_carries_the_grants_project_scope() {
        // A project-scoped pairing grant revokes exactly like an instance
        // one, but its audit row names the project it could touch.
        let h = Harness::new().await;
        let (code, verifier) = approval(
            &h,
            vec![Scope::ProjectRead],
            Resource::Project {
                project_id: "proj-x".to_string(),
            },
        )
        .await;
        let (status, body, _) = post_token(&h, token_body(&code, &verifier)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let bearer = body["access_token"].as_str().expect("bearer").to_string();
        let grant_id = body["grant_id"].as_str().expect("grant").to_string();
        let access = authority::authenticate(&h.state.pool, &bearer)
            .await
            .expect("lookup")
            .expect("live grant");
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/pairing/revoke")
            .body(axum::body::Body::empty())
            .expect("request");
        let res = authenticated_router()
            .layer(Extension(access))
            .with_state(h.state.clone())
            .oneshot(req)
            .await
            .expect("router call");
        assert_eq!(res.status(), StatusCode::OK);
        let (action, project_id, target_id, outcome): (
            String,
            Option<String>,
            Option<String>,
            String,
        ) = sqlx::query_as(
            "SELECT action, project_id, target_id, outcome FROM audit_log WHERE grant_id = ? \
                 ORDER BY id DESC LIMIT 1",
        )
        .bind(&grant_id)
        .fetch_one(&h.state.pool)
        .await
        .expect("audit");
        assert_eq!(action.as_str(), "grant.revoke");
        assert_eq!(project_id.as_deref(), Some("proj-x"));
        assert_eq!(target_id, None);
        assert_eq!(outcome.as_str(), "ok");
        h.finish().await;
    }

    #[tokio::test]
    async fn revoke_without_a_grant_is_unauthorized() {
        let h = Harness::new().await;
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/pairing/revoke")
            .body(axum::body::Body::empty())
            .expect("request");
        let res = authenticated_router()
            .with_state(h.state.clone())
            .oneshot(req)
            .await
            .expect("router call");
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        h.finish().await;
    }
}
