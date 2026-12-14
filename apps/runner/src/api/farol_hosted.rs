//! Hosted-tenancy surface refusals (stack spec §4.10).
//!
//! With `NOITE_TENANCY=hosted` the instance serves mutually hostile
//! strangers through one service principal (Outer), so the human and
//! developer surfaces stay off: sandboxes, the Noite MCP, Replay, the
//! browser-direct pairing flow, the GitHub App endpoints, and OIDC trust
//! creation/exchange refuse mechanically at the router. Human sign-in
//! (passkey ceremony pages, the OAuth authorization server, invites) stays
//! reachable for the operator over loopback only — the admin CLI (Unix
//! socket) is the other operator path. There is deliberately no
//! `NOITE_HOSTED_ALLOW_*` escape hatch: re-enabling any of this on a hosted
//! install is an owner decision that re-opens this module first.

use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::api_error::ApiError;
use crate::AppState;

/// Surfaces refused outright on hosted installs (also reported by `/ready`).
pub const REFUSED_SURFACES: &[&str] = &[
    "sandbox",
    "mcp",
    "replay",
    "pairing",
    "github",
    "oidc-trust",
];

/// Fully off on hosted installs: sandbox routes, the Noite MCP, Replay,
/// pairing, the GitHub webhook, and OIDC trust management answer 404 as if
/// unmounted. (On `/api/v1` the response-policy layer normalizes the body to
/// the shared `not_found` shape; the status is what the tests pin.)
pub async fn refuse_hosted(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if state.config.tenancy.is_hosted() {
        return ApiError::not_found("not available with NOITE_TENANCY=hosted").into_response();
    }
    next.run(req).await
}

/// Human sign-in stays operator-only on hosted installs: the peer must be
/// loopback (an SSH tunnel or direct loopback hit) *and* the visitor the
/// peer saw must be loopback too. In hosted prod every visitor arrives via
/// Caddy on 127.0.0.1, and Caddy always overwrites `X-Noite-Client-Ip`
/// from its own `{client_ip}` — so a loopback peer carrying a remote
/// visitor address is a forgery, answered 403. `X-Forwarded-For` and
/// `CF-Connecting-IP` are never read here. A missing peer (router unit
/// tests driving handlers via `oneshot`) reads as remote and refuses.
pub async fn loopback_only(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if state.config.tenancy.is_hosted() && !hosted_loopback_admitted(&req) {
        return ApiError::forbidden("human sign-in is loopback-only with NOITE_TENANCY=hosted")
            .into_response();
    }
    next.run(req).await
}

/// The operator check behind [`loopback_only`]: loopback peer, and the
/// `X-Noite-Client-Ip` header — when present — parses to a loopback
/// address. A present-but-remote (or unparseable) header with a loopback
/// peer means something between Caddy and the runner forged it.
fn hosted_loopback_admitted(req: &Request) -> bool {
    let peer_loopback = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|addr| addr.ip().to_canonical().is_loopback());
    if !peer_loopback {
        return false;
    }
    match req
        .headers()
        .get("x-noite-client-ip")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    {
        None => true,
        Some(raw) => raw
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.to_canonical().is_loopback()),
    }
}

/// The `/ready` hosted block: which surfaces refuse, and that human
/// sign-in is loopback-only. Non-hosted installs report inactive with an
/// empty list so the shape never moves.
pub fn ready_surface(hosted: bool) -> serde_json::Value {
    serde_json::json!({
        "active": hosted,
        "refused": if hosted {
            serde_json::Value::from_iter(REFUSED_SURFACES.iter().map(|s| (*s).to_string()))
        } else {
            serde_json::Value::Array(Vec::new())
        },
        "human_auth": if hosted { "loopback-only" } else { "configured" },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use serde_json::Value;
    use std::net::SocketAddr;
    use tower::ServiceExt;

    use crate::api::tests::Harness;
    use crate::models::new_id;

    async fn hosted_harness() -> Harness {
        Harness::with_config(|c| c.tenancy = crate::config::Tenancy::Hosted).await
    }

    /// Seed an instance-scoped grant and return its bearer.
    async fn instance_grant(h: &Harness, scopes: &str) -> String {
        let now = crate::models::now_iso();
        let principal = new_id();
        crate::authority::create_principal(&h.state.pool, &principal, "operator", "hosted-test")
            .await
            .expect("seed principal");
        let bearer = crate::authority::mint_bearer();
        sqlx::query(
            "INSERT INTO grant (id, principal_id, label, token_digest, scopes, resource_type, \
             project_id, target_id, expires_at, revoked_at, created_at) \
             VALUES (?, ?, ?, ?, ?, 'instance', NULL, NULL, NULL, NULL, ?)",
        )
        .bind(new_id())
        .bind(&principal)
        .bind("hosted-test")
        .bind(crate::authority::bearer_digest(&bearer))
        .bind(scopes)
        .bind(now)
        .execute(&h.state.pool)
        .await
        .expect("seed grant");
        bearer
    }

    async fn call(
        h: &Harness,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<Value>,
        peer: Option<SocketAddr>,
        client_ip: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        if let Some(ip) = client_ip {
            builder = builder.header("x-noite-client-ip", ip);
        }
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let mut req = builder
            .body(body.map_or(Body::empty(), |v| Body::from(v.to_string())))
            .expect("build request");
        if let Some(addr) = peer {
            req.extensions_mut().insert(ConnectInfo(addr));
        }
        let res = h.router.clone().oneshot(req).await.expect("router call");
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        (status, value)
    }

    fn loopback() -> Option<SocketAddr> {
        Some(SocketAddr::from(([127, 0, 0, 1], 41001)))
    }

    fn remote() -> Option<SocketAddr> {
        Some(SocketAddr::from(([203, 0, 113, 7], 41002)))
    }

    #[tokio::test]
    async fn hosted_refuses_sandbox_routes() {
        let h = hosted_harness().await;
        let admin = instance_grant(&h, r#"["instance:admin"]"#).await;
        let app = h.seed_app("boxed").await;
        // Fail-before shape: policy write, open, and list all refuse.
        let (status, _) = call(
            &h,
            "PUT",
            &format!("/api/v1/projects/{}/sandbox-policy", app.id),
            Some(&admin),
            Some(serde_json::json!({"enabled": true})),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(
            &h,
            "POST",
            &format!("/api/v1/projects/{}/sandboxes", app.id),
            Some(&admin),
            Some(serde_json::json!({"sha": "abc", "image": "img"})),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(
            &h,
            "GET",
            &format!("/api/v1/projects/{}/sandboxes", app.id),
            Some(&admin),
            None,
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        h.finish().await;
    }

    #[tokio::test]
    async fn hosted_refuses_mcp() {
        let h = hosted_harness().await;
        let admin = instance_grant(&h, r#"["instance:admin"]"#).await;
        let (status, body) = call(
            &h,
            "POST",
            "/api/v1/mcp",
            Some(&admin),
            Some(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})),
            None, None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], "not_found");
        h.finish().await;
    }

    #[tokio::test]
    async fn hosted_refuses_replay() {
        let h = hosted_harness().await;
        let admin = instance_grant(&h, r#"["instance:admin"]"#).await;
        let app = h.seed_app("replayed").await;
        let (status, _) = call(
            &h,
            "POST",
            "/api/v1/replays",
            Some(&admin),
            Some(serde_json::json!({"projectId": app.id, "baseSha": "a", "headSha": "b", "scenario": "s"})),
            None, None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // The public replay-link reader refuses too.
        let (status, _) = call(
            &h,
            "GET",
            "/api/v1/replay-links/rt_123",
            None,
            None,
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        h.finish().await;
    }

    #[tokio::test]
    async fn hosted_refuses_pairing() {
        let h = hosted_harness().await;
        let (status, _) = call(
            &h,
            "POST",
            "/api/v1/pairing/token",
            None,
            Some(serde_json::json!({"grant_type": "authorization_code", "code": "ap_x", "code_verifier": "v"})),
            None, None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let admin = instance_grant(&h, r#"["instance:admin"]"#).await;
        let (status, _) = call(
            &h,
            "POST",
            "/api/v1/pairing/revoke",
            Some(&admin),
            None,
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        h.finish().await;
    }

    #[tokio::test]
    async fn hosted_refuses_github_and_oidc_trust() {
        let h = hosted_harness().await;
        let (status, _) = call(
            &h,
            "POST",
            "/webhooks/github",
            None,
            Some(serde_json::json!({})),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let admin = instance_grant(&h, r#"["instance:admin"]"#).await;
        for (method, path) in [
            ("POST", "/api/v1/oidc-trust".to_string()),
            ("GET", "/api/v1/oidc-trust".to_string()),
        ] {
            let (status, _) = call(
                &h,
                method,
                &path,
                Some(&admin),
                (method == "POST").then(
                    || serde_json::json!({"repository": "o/r", "audience": "a", "scopes": []}),
                ),
                None,
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
        }
        h.finish().await;
    }

    #[tokio::test]
    async fn hosted_human_auth_needs_loopback_peer_and_visitor() {
        // Fail-before probe: in hosted prod Caddy reaches the runner on
        // 127.0.0.1 for every visitor, so the peer alone must not admit —
        // the visitor Caddy saw has to be loopback too.
        let h = hosted_harness().await;
        // No peer (unit-test oneshot): refused.
        let (status, _) = call(&h, "GET", "/auth/signin", None, None, None, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = call(&h, "POST", "/oauth/token", None, None, None, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Loopback peer carrying a remote visitor (forged between Caddy
        // and the runner): refused. This is the hosted-prod shape for an
        // internet visitor, and the review's probe.
        let (status, _) = call(
            &h,
            "GET",
            "/.well-known/oauth-authorization-server",
            None,
            None,
            loopback(),
            Some("203.0.113.5"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Non-loopback peer: refused regardless of header.
        for client_ip in [None, Some("127.0.0.1")] {
            let (status, _) =
                call(&h, "GET", "/auth/signin", None, None, remote(), client_ip).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        // Loopback peer, no header (direct loopback hit): admitted.
        let (status, _) = call(&h, "GET", "/auth/signin", None, None, loopback(), None).await;
        assert_ne!(status, StatusCode::FORBIDDEN);
        assert_ne!(status, StatusCode::NOT_FOUND);
        // Loopback peer + loopback visitor (Caddy loopback or SSH tunnel):
        // admitted.
        let (status, _) = call(
            &h,
            "GET",
            "/auth/signin",
            None,
            None,
            loopback(),
            Some("127.0.0.1"),
        )
        .await;
        assert_ne!(status, StatusCode::FORBIDDEN);
        assert_ne!(status, StatusCode::NOT_FOUND);
        h.finish().await;
    }

    #[tokio::test]
    async fn hosted_grant_mint_refuses_sandbox_scope() {
        // `project:sandbox` is never mintable (400, like elsewhere); the
        // hosted router refusal is what additionally closes the surface.
        let h = hosted_harness().await;
        let minter = instance_grant(&h, r#"["instance:grants"]"#).await;
        let app = h.seed_app("grant-boxed").await;
        let (status, _) = call(
            &h,
            "POST",
            "/api/v1/grants",
            Some(&minter),
            Some(serde_json::json!({
                "projectId": app.id,
                "scopes": ["project:sandbox"],
                "label": "hosted-sandbox-attempt",
            })),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        h.finish().await;
    }

    #[tokio::test]
    async fn hosted_ready_reports_refused_surface() {
        // The gate may fail closed here (no cgroup containment in the
        // unit-test process); the hosted block is reported either way.
        let h = hosted_harness().await;
        let (_status, body) = call(&h, "GET", "/ready", None, None, None, None).await;
        assert_eq!(body["tenancy"], "hosted");
        assert_eq!(body["hosted"]["active"], true);
        assert_eq!(
            body["hosted"]["refused"],
            serde_json::json!([
                "sandbox",
                "mcp",
                "replay",
                "pairing",
                "github",
                "oidc-trust"
            ])
        );
        assert_eq!(body["hosted"]["human_auth"], "loopback-only");
        h.finish().await;
    }

    #[tokio::test]
    async fn non_hosted_surface_untouched() {
        // The same routes stay live on a default (single) install: the
        // guard is tenancy-gated, not global. MCP answers its tool list
        // where hosted answers 404.
        let h = Harness::new().await;
        let admin = instance_grant(&h, r#"["instance:admin"]"#).await;
        let (status, _) = call(
            &h,
            "POST",
            "/api/v1/mcp",
            Some(&admin),
            Some(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})),
            None, None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = call(&h, "GET", "/ready", None, None, None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["hosted"]["active"], false);
        h.finish().await;
    }
}
