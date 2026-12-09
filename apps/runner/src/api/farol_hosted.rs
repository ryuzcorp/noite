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
/// unmounted. (On `/v2` the response-policy layer normalizes the body to
/// the shared `not_found` shape; the status is what the tests pin.)
pub async fn refuse_hosted(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if state.config.tenancy.is_hosted() {
        return ApiError::not_found("not available with NOITE_TENANCY=hosted").into_response();
    }
    next.run(req).await
}

/// Human sign-in stays operator-only on hosted installs: loopback (an SSH
/// tunnel) passes, anything else answers 403. Test requests carry no
/// `ConnectInfo` and read as remote, which is exactly the refusal the
/// router-level tests pin.
pub async fn loopback_only(State(state): State<AppState>, req: Request, next: Next) -> Response {
    if state.config.tenancy.is_hosted() {
        let loopback = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .is_some_and(|addr| addr.ip().is_loopback());
        if !loopback {
            return ApiError::forbidden("human sign-in is loopback-only with NOITE_TENANCY=hosted")
                .into_response();
        }
    }
    next.run(req).await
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
        loopback: bool,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(path);
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let mut req = builder
            .body(body.map_or(Body::empty(), |v| Body::from(v.to_string())))
            .expect("build request");
        if loopback {
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 41001))));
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

    #[tokio::test]
    async fn hosted_refuses_sandbox_routes() {
        let h = hosted_harness().await;
        let admin = instance_grant(&h, r#"["instance:admin"]"#).await;
        let app = h.seed_app("boxed").await;
        // Fail-before shape: policy write, open, and list all refuse.
        let (status, _) = call(
            &h,
            "PUT",
            &format!("/v2/projects/{}/sandbox-policy", app.id),
            Some(&admin),
            Some(serde_json::json!({"enabled": true})),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(
            &h,
            "POST",
            &format!("/v2/projects/{}/sandboxes", app.id),
            Some(&admin),
            Some(serde_json::json!({"sha": "abc", "image": "img"})),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = call(
            &h,
            "GET",
            &format!("/v2/projects/{}/sandboxes", app.id),
            Some(&admin),
            None,
            false,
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
            "/v2/mcp",
            Some(&admin),
            Some(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})),
            false,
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
            "/v2/replays",
            Some(&admin),
            Some(serde_json::json!({"projectId": app.id, "baseSha": "a", "headSha": "b", "scenario": "s"})),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // The public replay-link reader refuses too.
        let (status, _) = call(&h, "GET", "/v2/replay-links/rt_123", None, None, false).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        h.finish().await;
    }

    #[tokio::test]
    async fn hosted_refuses_pairing() {
        let h = hosted_harness().await;
        let (status, _) = call(
            &h,
            "POST",
            "/v2/pairing/token",
            None,
            Some(serde_json::json!({"grant_type": "authorization_code", "code": "ap_x", "code_verifier": "v"})),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let admin = instance_grant(&h, r#"["instance:admin"]"#).await;
        let (status, _) = call(&h, "POST", "/v2/pairing/revoke", Some(&admin), None, false).await;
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
            false,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let admin = instance_grant(&h, r#"["instance:admin"]"#).await;
        for (method, path) in [
            ("POST", "/v2/oidc-trust".to_string()),
            ("GET", "/v2/oidc-trust".to_string()),
        ] {
            let (status, _) = call(
                &h,
                method,
                &path,
                Some(&admin),
                (method == "POST").then(
                    || serde_json::json!({"repository": "o/r", "audience": "a", "scopes": []}),
                ),
                false,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
        }
        h.finish().await;
    }

    #[tokio::test]
    async fn hosted_human_auth_is_loopback_only() {
        let h = hosted_harness().await;
        // Remote: refused, even with no session involved.
        let (status, _) = call(&h, "GET", "/auth/signin", None, None, false).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = call(&h, "GET", "/oauth/authorize?client_id=x", None, None, false).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = call(&h, "POST", "/oauth/token", None, None, false).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Loopback: the operator path stays open (not a hosted refusal).
        let (status, _) = call(&h, "GET", "/auth/signin", None, None, true).await;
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
            "/v2/grants",
            Some(&minter),
            Some(serde_json::json!({
                "projectId": app.id,
                "scopes": ["project:sandbox"],
                "label": "hosted-sandbox-attempt",
            })),
            false,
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
        let (_status, body) = call(&h, "GET", "/ready", None, None, false).await;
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
            "/v2/mcp",
            Some(&admin),
            Some(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = call(&h, "GET", "/ready", None, None, false).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["hosted"]["active"], false);
        h.finish().await;
    }
}
