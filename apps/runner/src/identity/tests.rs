use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use crate::api::tests::Harness;

use super::store;

async fn seed_user(h: &Harness, email: &str, name: &str) -> String {
    store::create_user(&h.state.pool, email, true, "", name)
        .await
        .expect("seed identity user")
        .id
}

async fn seed_session(h: &Harness, user_id: &str) -> String {
    let mut conn = h.state.pool.acquire().await.expect("acquire");
    let (_, token) = store::create_session(&mut conn, user_id)
        .await
        .expect("identity session");
    token
}

#[tokio::test]
async fn edge_code_is_single_use_expiring_and_bound() {
    let h = Harness::new().await;
    let user_id = seed_user(&h, "ada@example.com", "Ada Lovelace").await;
    let group = store::create_group(&h.state.pool, "engineering")
        .await
        .unwrap();
    store::add_group_member(&h.state.pool, &group.id, &user_id)
        .await
        .unwrap();

    let code = super::edge::mint_edge_code(&h.state.pool, &user_id, "proj-1", "app.localhost")
        .await
        .unwrap();
    // Wrong project and wrong host do not consume the code.
    assert!(
        super::edge::redeem_code(&h.state.pool, &code, "proj-2", "app.localhost")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        super::edge::redeem_code(&h.state.pool, &code, "proj-1", "other.localhost")
            .await
            .unwrap()
            .is_none()
    );
    let identity = super::edge::redeem_code(&h.state.pool, &code, "proj-1", "APP.localhost:9080")
        .await
        .unwrap()
        .expect("code redeems for exact binding");
    assert_eq!(identity.user_id, user_id);
    assert_eq!(identity.sub, user_id);
    assert_eq!(identity.email, "ada@example.com");
    assert_eq!(identity.name, "Ada Lovelace");
    assert_eq!(identity.groups, vec!["engineering".to_string()]);
    // Single use: the second redemption is refused.
    assert!(
        super::edge::redeem_code(&h.state.pool, &code, "proj-1", "app.localhost")
            .await
            .unwrap()
            .is_none()
    );

    let expired = super::edge::mint_edge_code(&h.state.pool, &user_id, "proj-1", "app.localhost")
        .await
        .unwrap();
    sqlx::query("UPDATE identity_edge_code SET expires_at = '2000-01-01T00:00:00.000Z'")
        .execute(&h.state.pool)
        .await
        .unwrap();
    assert!(
        super::edge::redeem_code(&h.state.pool, &expired, "proj-1", "app.localhost")
            .await
            .unwrap()
            .is_none()
    );
    h.finish().await;
}

#[tokio::test]
async fn edge_session_rejects_wrong_binding_expiry_revocation_and_disabled_user() {
    let h = Harness::new().await;
    let user_id = seed_user(&h, "grace@example.com", "Grace Hopper").await;
    let token = super::edge::create_session(&h.state.pool, "proj-1", "app.localhost", &user_id)
        .await
        .unwrap();
    assert!(
        super::edge::resolve_session(&h.state.pool, &token, "proj-2", "app.localhost")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        super::edge::resolve_session(&h.state.pool, &token, "proj-1", "other.localhost")
            .await
            .unwrap()
            .is_none()
    );
    let resolved =
        super::edge::resolve_session(&h.state.pool, &token, "proj-1", "app.localhost:9080")
            .await
            .unwrap()
            .expect("session resolves");
    assert_eq!(resolved.user_id, user_id);

    // Sliding idle expiry.
    sqlx::query("UPDATE identity_edge_session SET idle_expires_at = '2000-01-01T00:00:00.000Z'")
        .execute(&h.state.pool)
        .await
        .unwrap();
    assert!(
        super::edge::resolve_session(&h.state.pool, &token, "proj-1", "app.localhost")
            .await
            .unwrap()
            .is_none()
    );

    // Absolute expiry (idle still future).
    let token2 = super::edge::create_session(&h.state.pool, "proj-1", "app.localhost", &user_id)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE identity_edge_session SET absolute_expires_at = '2000-01-01T00:00:00.000Z' WHERE id = (SELECT id FROM identity_edge_session ORDER BY created_at DESC LIMIT 1)",
    )
    .execute(&h.state.pool)
    .await
    .unwrap();
    assert!(
        super::edge::resolve_session(&h.state.pool, &token2, "proj-1", "app.localhost")
            .await
            .unwrap()
            .is_none()
    );

    // Explicit revocation.
    let token3 = super::edge::create_session(&h.state.pool, "proj-1", "app.localhost", &user_id)
        .await
        .unwrap();
    super::edge::revoke_session(&h.state.pool, &token3)
        .await
        .unwrap();
    assert!(
        super::edge::resolve_session(&h.state.pool, &token3, "proj-1", "app.localhost")
            .await
            .unwrap()
            .is_none()
    );

    // Disabled user: an existing session stops resolving immediately.
    let token4 = super::edge::create_session(&h.state.pool, "proj-1", "app.localhost", &user_id)
        .await
        .unwrap();
    store::disable_user(&h.state.pool, &user_id).await.unwrap();
    assert!(
        super::edge::resolve_session(&h.state.pool, &token4, "proj-1", "app.localhost")
            .await
            .unwrap()
            .is_none()
    );

    let groups = super::edge::user_groups(&h.state.pool, &user_id)
        .await
        .unwrap();
    assert!(groups.is_empty());
    h.finish().await;
}

#[tokio::test]
async fn edge_authorize_redirects_to_callback_with_bound_code() {
    let h = Harness::new().await;
    let app = h.seed_app("myapp").await;
    let user_id = seed_user(&h, "linus@example.com", "Linus").await;
    let session = seed_session(&h, &user_id).await;

    let return_to = "http://myapp.localhost:9080/privacy?tab=1";
    let path = format!(
        "/edge/authorize?project={}&return_to={}&state=state123",
        app.id,
        urlencode(return_to)
    );
    // Without a session, bounce to the identity sign-in page preserving the
    // full authorize URL.
    let req = Request::get(&path)
        .header("host", "id.localhost:9080")
        .body(Body::empty())
        .unwrap();
    let res = h.router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::FOUND);
    let loc = res.headers()["location"].to_str().unwrap().to_string();
    assert!(
        loc.starts_with("http://id.localhost:9080/signin?next="),
        "{loc}"
    );

    let req = Request::get(&path)
        .header("host", "id.localhost:9080")
        .header("cookie", format!("{}={}", store::SESSION_COOKIE, session))
        .body(Body::empty())
        .unwrap();
    let res = h.router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::FOUND);
    let loc = res.headers()["location"].to_str().unwrap().to_string();
    let callback = reqwest::Url::parse(&loc).unwrap();
    assert_eq!(callback.host_str(), Some("myapp.localhost"));
    assert_eq!(callback.port(), Some(9080));
    assert_eq!(callback.path(), "/__noite/auth/callback");
    let mut code = None;
    let mut state = None;
    for (k, v) in callback.query_pairs() {
        if k == "code" {
            code = Some(v.to_string());
        }
        if k == "state" {
            state = Some(v.to_string());
        }
    }
    assert_eq!(state.as_deref(), Some("state123"));
    let identity = super::edge::redeem_code(
        &h.state.pool,
        code.as_deref().unwrap(),
        &app.id,
        "myapp.localhost",
    )
    .await
    .unwrap()
    .expect("code binds project and callback host");
    assert_eq!(identity.user_id, user_id);

    // The identity routes exist only on id.<base>.
    let req = Request::get(&path)
        .header("host", "api.localhost:9080")
        .body(Body::empty())
        .unwrap();
    let res = h.router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // A return_to host that is not the project's is refused.
    let bad = format!(
        "/edge/authorize?project={}&return_to={}&state=x",
        app.id,
        urlencode("http://other.localhost:9080/")
    );
    let req = Request::get(&bad)
        .header("host", "id.localhost:9080")
        .header("cookie", format!("{}={}", store::SESSION_COOKIE, session))
        .body(Body::empty())
        .unwrap();
    let res = h.router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    h.finish().await;
}

fn urlencode(raw: &str) -> String {
    let mut out = String::new();
    for b in raw.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}
