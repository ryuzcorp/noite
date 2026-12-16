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

// ---------------------------------------------------------------------------
// OIDC + pages acceptance tests
// ---------------------------------------------------------------------------

use crate::authority::webauthn::test_support::SoftAuth;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde_json::{json, Value};

const ID_HOST: &str = "id.localhost:9080";
const ID_ORIGIN: &str = "http://id.localhost:9080";
const PKCE_VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const PKCE_CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

struct Resp {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

impl Resp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    fn header(&self, name: &str) -> String {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string()
    }
    fn location(&self) -> String {
        self.header("location")
    }
    fn set_cookie(&self) -> String {
        self.header("set-cookie")
    }
}

async fn req(
    h: &Harness,
    method: &str,
    path: &str,
    host: Option<&str>,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Resp {
    let mut b = Request::builder().method(method).uri(path);
    if let Some(host) = host {
        b = b.header("host", host);
    }
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let body = match body {
        Some(body) => Body::from(body.to_string()),
        None => Body::empty(),
    };
    let res = h
        .router
        .clone()
        .oneshot(b.body(body).expect("request"))
        .await
        .expect("router");
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("body");
    Resp {
        status,
        headers,
        body: bytes.to_vec(),
    }
}

async fn id_post_json(h: &Harness, path: &str, cookie: Option<&str>, body: Value) -> Resp {
    let mut headers: Vec<(&str, &str)> =
        vec![("content-type", "application/json"), ("origin", ID_ORIGIN)];
    let cookie_header = cookie.map(|c| format!("{}={}", store::SESSION_COOKIE, c));
    if let Some(c) = cookie_header.as_deref() {
        headers.push(("cookie", c));
    }
    let payload = body.to_string();
    req(h, "POST", path, Some(ID_HOST), &headers, Some(&payload)).await
}

async fn id_get(h: &Harness, path: &str, cookie: Option<&str>) -> Resp {
    let mut headers: Vec<(&str, &str)> = Vec::new();
    let cookie_header = cookie.map(|c| format!("{}={}", store::SESSION_COOKIE, c));
    if let Some(c) = cookie_header.as_deref() {
        headers.push(("cookie", c));
    }
    req(h, "GET", path, Some(ID_HOST), &headers, None).await
}

async fn seed_admin(h: &Harness) {
    let token = crate::api::tests::TOKEN;
    let now = crate::models::now_iso();
    sqlx::query(
        "INSERT OR IGNORE INTO principal (id, kind, created_at) VALUES ('admin-op', 'operator', ?)",
    )
    .bind(&now)
    .execute(&h.state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT OR IGNORE INTO grant (id, principal_id, label, token_digest, scopes, resource_type, created_at) \
         VALUES ('admin-grant', 'admin-op', 'test', ?, '[\"instance:admin\"]', 'instance', ?)",
    )
    .bind(crate::authority::bearer_digest(token))
    .bind(&now)
    .execute(&h.state.pool)
    .await
    .unwrap();
}

async fn admin_post(h: &Harness, path: &str, body: Value) -> (StatusCode, Value) {
    h.rest("POST", &format!("/api/v1{path}"), Some(body)).await
}

async fn admin_patch(h: &Harness, path: &str, body: Value) -> (StatusCode, Value) {
    h.rest("PATCH", &format!("/api/v1{path}"), Some(body)).await
}

async fn create_test_client(
    h: &Harness,
    name: &str,
    public: bool,
    redirects: Vec<&str>,
    groups: Vec<&str>,
    open_to_all: bool,
) -> (String, Option<String>) {
    seed_admin(h).await;
    let (status, value) = admin_post(
        h,
        "/identity/clients",
        json!({
            "name": name,
            "public": public,
            "redirectUris": redirects,
            "postLogoutRedirectUris": [],
            "allowedGroups": groups,
            "openToAll": open_to_all,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{value}");
    let id = value["id"].as_str().unwrap().to_string();
    let secret = value
        .get("secret")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    (id, secret)
}

fn authorize_query(
    client_id: &str,
    redirect_uri: &str,
    scope: &str,
    extra: &[(&str, &str)],
) -> String {
    let mut pairs: Vec<(&str, String)> = vec![
        ("response_type", "code".to_string()),
        ("client_id", client_id.to_string()),
        ("redirect_uri", redirect_uri.to_string()),
        ("scope", scope.to_string()),
        ("state", "state-1".to_string()),
        ("nonce", "nonce-1".to_string()),
        ("code_challenge", PKCE_CHALLENGE.to_string()),
        ("code_challenge_method", "S256".to_string()),
    ];
    for (k, v) in extra {
        pairs.push((k, (*v).to_string()));
    }
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", urlencode(k), urlencode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Drive authorize -> consent -> code redirect for a signed-in user.
async fn authorize_for_code(h: &Harness, cookie: &str, query: &str) -> Resp {
    let first = id_get(h, &format!("/authorize?{query}"), Some(cookie)).await;
    assert_eq!(
        first.status,
        StatusCode::OK,
        "consent page expected: {}",
        first.text()
    );
    assert!(first.text().contains("Authorize"), "{}", first.text());
    let form = format!("{query}&decision=allow");
    req(
        h,
        "POST",
        "/consent",
        Some(ID_HOST),
        &[
            ("content-type", "application/x-www-form-urlencoded"),
            ("origin", ID_ORIGIN),
            ("cookie", &format!("{}={cookie}", store::SESSION_COOKIE)),
        ],
        Some(&form),
    )
    .await
}

fn code_from_location(location: &str) -> (String, String) {
    let url = reqwest::Url::parse(location).unwrap();
    let mut code = String::new();
    let mut state = String::new();
    for (k, v) in url.query_pairs() {
        if k == "code" {
            code = v.to_string();
        }
        if k == "state" {
            state = v.to_string();
        }
    }
    (code, state)
}

fn form_body(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", urlencode(k), urlencode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

async fn token_form(h: &Harness, headers: &[(&str, &str)], pairs: &[(&str, &str)]) -> Resp {
    let mut all: Vec<(&str, &str)> = vec![("content-type", "application/x-www-form-urlencoded")];
    all.extend_from_slice(headers);
    let body = form_body(pairs);
    req(h, "POST", "/token", Some(ID_HOST), &all, Some(&body)).await
}

fn basic_header(client_id: &str, secret: &str) -> String {
    use base64::engine::general_purpose::STANDARD;
    format!("Basic {}", STANDARD.encode(format!("{client_id}:{secret}")))
}

#[tokio::test]
async fn discovery_document_advertises_the_provider() {
    let h = Harness::new().await;
    let res = id_get(&h, "/.well-known/openid-configuration", None).await;
    assert_eq!(res.status, StatusCode::OK);
    let doc = res.json();
    assert_eq!(doc["issuer"], ID_ORIGIN);
    assert_eq!(
        doc["authorization_endpoint"],
        format!("{ID_ORIGIN}/authorize")
    );
    assert_eq!(doc["token_endpoint"], format!("{ID_ORIGIN}/token"));
    assert_eq!(doc["userinfo_endpoint"], format!("{ID_ORIGIN}/userinfo"));
    assert_eq!(doc["jwks_uri"], format!("{ID_ORIGIN}/jwks"));
    assert_eq!(
        doc["end_session_endpoint"],
        format!("{ID_ORIGIN}/end_session")
    );
    assert_eq!(doc["response_types_supported"], json!(["code"]));
    assert_eq!(
        doc["grant_types_supported"],
        json!(["authorization_code", "refresh_token"])
    );
    assert_eq!(
        doc["id_token_signing_alg_values_supported"],
        json!(["ES256"])
    );
    assert_eq!(
        doc["scopes_supported"],
        json!(["openid", "profile", "email", "groups"])
    );
    assert_eq!(doc["code_challenge_methods_supported"], json!(["S256"]));
    assert_eq!(
        doc["token_endpoint_auth_methods_supported"],
        json!(["client_secret_basic", "client_secret_post", "none"])
    );
    // JWKS is published at both /jwks and /.well-known/jwks.json.
    let jwks = id_get(&h, "/jwks", None).await;
    assert_eq!(jwks.status, StatusCode::OK);
    let keys = jwks.json()["keys"].as_array().cloned().unwrap_or_default();
    assert!(!keys.is_empty());
    assert_eq!(keys[0]["kty"], "EC");
    assert_eq!(keys[0]["crv"], "P-256");
    assert_eq!(keys[0]["alg"], "ES256");
    // The identity routes do not answer on another host.
    let wrong = req(&h, "GET", "/jwks", Some("api.localhost:9080"), &[], None).await;
    assert_eq!(wrong.status, StatusCode::NOT_FOUND);
    h.finish().await;
}

#[tokio::test]
async fn code_pkce_flow_id_token_verifies_against_jwks_with_nonce() {
    let h = Harness::new().await;
    let user_id = seed_user(&h, "ada@example.com", "Ada Lovelace").await;
    let group = store::create_group(&h.state.pool, "engineering")
        .await
        .unwrap();
    store::add_group_member(&h.state.pool, &group.id, &user_id)
        .await
        .unwrap();
    let session = seed_session(&h, &user_id).await;
    let (client_id, secret) = create_test_client(
        &h,
        "Test App",
        false,
        vec!["https://app.example/callback"],
        vec![&group.id],
        false,
    )
    .await;
    let secret = secret.expect("confidential secret");
    let query = authorize_query(
        &client_id,
        "https://app.example/callback",
        "openid profile email groups",
        &[],
    );
    let consent = authorize_for_code(&h, &session, &query).await;
    assert_eq!(consent.status, StatusCode::FOUND, "{}", consent.text());
    let (code, state) = code_from_location(&consent.location());
    assert_eq!(state, "state-1");
    assert!(!code.is_empty());

    let basic = basic_header(&client_id, &secret);
    let token = token_form(
        &h,
        &[("authorization", &basic)],
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", "https://app.example/callback"),
            ("code_verifier", PKCE_VERIFIER),
        ],
    )
    .await;
    assert_eq!(token.status, StatusCode::OK, "{}", token.text());
    let tok = token.json();
    assert_eq!(tok["token_type"], "Bearer");
    let access_token = tok["access_token"].as_str().unwrap().to_string();
    let id_token = tok["id_token"].as_str().unwrap().to_string();
    let refresh_token = tok["refresh_token"].as_str().unwrap().to_string();
    assert_eq!(tok["scope"], "openid profile email groups");

    // Verify the ID token against the published JWKS.
    let jwks = id_get(&h, "/jwks", None).await.json();
    let claims = super::jwt::verify_jwt(&jwks, &id_token).expect("ID token signature verifies");
    assert_eq!(claims["iss"], ID_ORIGIN);
    assert_eq!(claims["sub"], user_id);
    assert_eq!(claims["aud"], client_id);
    assert_eq!(claims["nonce"], "nonce-1");
    assert_eq!(claims["name"], "Ada Lovelace");
    assert_eq!(claims["preferred_username"], "ada");
    assert_eq!(claims["email"], "ada@example.com");
    assert_eq!(claims["email_verified"], true);
    assert_eq!(claims["groups"], json!(["engineering"]));
    let exp = claims["exp"].as_i64().unwrap();
    let iat = claims["iat"].as_i64().unwrap();
    assert!(exp > iat);
    // Tampered ID token is refused.
    let mut tampered = id_token.clone();
    let last = tampered.pop().unwrap();
    tampered.push(if last == 'A' { 'B' } else { 'A' });
    assert!(super::jwt::verify_jwt(&jwks, &tampered).is_err());

    // Rotating the signing key publishes a new active key while the old
    // public key stays in the JWKS so already-issued tokens still verify.
    let master = h.state.config.require_master_key().unwrap();
    let new_kid = super::jwt::rotate_signing_key(&h.state.pool, master)
        .await
        .unwrap();
    let jwks_after = id_get(&h, "/jwks", None).await.json();
    let keys = jwks_after["keys"].as_array().unwrap();
    assert!(keys.len() >= 2, "{jwks_after}");
    assert!(keys.iter().any(|k| k["kid"] == new_kid));
    assert!(super::jwt::verify_jwt(&jwks_after, &id_token).is_ok());

    // Authorization code is single use.
    let replay = token_form(
        &h,
        &[("authorization", &basic)],
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", "https://app.example/callback"),
            ("code_verifier", PKCE_VERIFIER),
        ],
    )
    .await;
    assert_eq!(replay.status, StatusCode::BAD_REQUEST);
    assert_eq!(replay.json()["error"], "invalid_grant");

    // Userinfo carries the scoped claims for the access token.
    let userinfo = req(
        &h,
        "GET",
        "/userinfo",
        Some(ID_HOST),
        &[("authorization", &format!("Bearer {access_token}"))],
        None,
    )
    .await;
    assert_eq!(userinfo.status, StatusCode::OK, "{}", userinfo.text());
    let claims = userinfo.json();
    assert_eq!(claims["sub"], user_id);
    assert_eq!(claims["name"], "Ada Lovelace");
    assert_eq!(claims["preferred_username"], "ada");
    assert_eq!(claims["email"], "ada@example.com");
    assert_eq!(claims["email_verified"], true);
    assert_eq!(claims["groups"], json!(["engineering"]));

    // Refresh token rotates and the old token's reuse kills the family.
    let refreshed = token_form(
        &h,
        &[],
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &refresh_token),
            ("client_id", &client_id),
            ("client_secret", &secret),
        ],
    )
    .await;
    assert_eq!(refreshed.status, StatusCode::OK, "{}", refreshed.text());
    let refreshed_json = refreshed.json();
    let new_refresh = refreshed_json["refresh_token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(new_refresh, refresh_token);
    assert!(refreshed_json.get("id_token").is_some());
    let reuse = token_form(
        &h,
        &[],
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &refresh_token),
            ("client_id", &client_id),
            ("client_secret", &secret),
        ],
    )
    .await;
    assert_eq!(reuse.status, StatusCode::BAD_REQUEST);
    assert_eq!(reuse.json()["error"], "invalid_grant");
    let after_reuse = token_form(
        &h,
        &[],
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &new_refresh),
            ("client_id", &client_id),
            ("client_secret", &secret),
        ],
    )
    .await;
    assert_eq!(
        after_reuse.status,
        StatusCode::BAD_REQUEST,
        "reuse must revoke the whole family"
    );
    h.finish().await;
}

#[tokio::test]
async fn userinfo_releases_only_claims_for_granted_scopes() {
    let h = Harness::new().await;
    let user_id = seed_user(&h, "grace@example.com", "Grace Hopper").await;
    let group = store::create_group(&h.state.pool, "navy").await.unwrap();
    store::add_group_member(&h.state.pool, &group.id, &user_id)
        .await
        .unwrap();
    let session = seed_session(&h, &user_id).await;
    let (client_id, secret) = create_test_client(
        &h,
        "Scoped App",
        false,
        vec!["https://app.example/callback"],
        vec![],
        true,
    )
    .await;
    let secret = secret.unwrap();
    let query = authorize_query(
        &client_id,
        "https://app.example/callback",
        "openid profile",
        &[],
    );
    let consent = authorize_for_code(&h, &session, &query).await;
    assert_eq!(consent.status, StatusCode::FOUND, "{}", consent.text());
    let (code, _) = code_from_location(&consent.location());
    let basic = basic_header(&client_id, &secret);
    let token = token_form(
        &h,
        &[("authorization", &basic)],
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", "https://app.example/callback"),
            ("code_verifier", PKCE_VERIFIER),
        ],
    )
    .await;
    assert_eq!(token.status, StatusCode::OK, "{}", token.text());
    let access = token.json()["access_token"].as_str().unwrap().to_string();
    let userinfo = req(
        &h,
        "GET",
        "/userinfo",
        Some(ID_HOST),
        &[("authorization", &format!("Bearer {access}"))],
        None,
    )
    .await;
    assert_eq!(userinfo.status, StatusCode::OK);
    let claims = userinfo.json();
    assert_eq!(claims["sub"], user_id);
    assert_eq!(claims["name"], "Grace Hopper");
    assert_eq!(claims["preferred_username"], "grace");
    assert!(claims.get("email").is_none(), "{claims}");
    assert!(claims.get("groups").is_none(), "{claims}");
    // The ID token has the same scoped claims and no others.
    let jwks = id_get(&h, "/jwks", None).await.json();
    let id_claims =
        super::jwt::verify_jwt(&jwks, token.json()["id_token"].as_str().unwrap()).unwrap();
    assert_eq!(id_claims["name"], "Grace Hopper");
    assert!(id_claims.get("email").is_none());
    assert!(id_claims.get("groups").is_none());
    // Missing bearer is refused.
    let anon = id_get(&h, "/userinfo", None).await;
    assert_eq!(anon.status, StatusCode::UNAUTHORIZED);
    h.finish().await;
}

#[tokio::test]
async fn client_secret_auth_methods_and_public_pkce() {
    let h = Harness::new().await;
    let user_id = seed_user(&h, "linus@example.com", "Linus").await;
    let session = seed_session(&h, &user_id).await;
    let redirect = "https://app.example/callback";

    // Confidential client: client_secret_basic and client_secret_post both
    // authenticate; a wrong secret is refused.
    let (client_id, secret) =
        create_test_client(&h, "Confidential", false, vec![redirect], vec![], true).await;
    let secret = secret.unwrap();
    let query = authorize_query(&client_id, redirect, "openid", &[]);
    let consent = authorize_for_code(&h, &session, &query).await;
    let (code_basic, _) = code_from_location(&consent.location());
    let basic = basic_header(&client_id, &secret);
    let ok_basic = token_form(
        &h,
        &[("authorization", &basic)],
        &[
            ("grant_type", "authorization_code"),
            ("code", &code_basic),
            ("redirect_uri", redirect),
            ("code_verifier", PKCE_VERIFIER),
        ],
    )
    .await;
    assert_eq!(ok_basic.status, StatusCode::OK, "{}", ok_basic.text());

    // Consent already granted: authorize returns a redirect directly.
    let direct = id_get(&h, &format!("/authorize?{query}"), Some(&session)).await;
    assert_eq!(direct.status, StatusCode::FOUND, "{}", direct.text());
    let (code_post, _) = code_from_location(&direct.location());
    let ok_post = token_form(
        &h,
        &[],
        &[
            ("grant_type", "authorization_code"),
            ("code", &code_post),
            ("redirect_uri", redirect),
            ("code_verifier", PKCE_VERIFIER),
            ("client_id", &client_id),
            ("client_secret", &secret),
        ],
    )
    .await;
    assert_eq!(ok_post.status, StatusCode::OK, "{}", ok_post.text());

    let wrong = token_form(
        &h,
        &[],
        &[
            ("grant_type", "authorization_code"),
            ("code", "bogus"),
            ("redirect_uri", redirect),
            ("client_id", &client_id),
            ("client_secret", "wrong-secret"),
        ],
    )
    .await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    assert_eq!(wrong.json()["error"], "invalid_client");
    // Both basic and form secret together are refused.
    let both = token_form(
        &h,
        &[("authorization", &basic)],
        &[
            ("grant_type", "authorization_code"),
            ("code", "bogus"),
            ("redirect_uri", redirect),
            ("client_id", &client_id),
            ("client_secret", &secret),
        ],
    )
    .await;
    assert_eq!(both.status, StatusCode::BAD_REQUEST);
    assert_eq!(both.json()["error"], "invalid_request");

    // Public client: PKCE only, secretless token exchange; sending a secret
    // is refused.
    let (pub_id, pub_secret) =
        create_test_client(&h, "Public", true, vec![redirect], vec![], true).await;
    assert!(pub_secret.is_none());
    let pub_query = authorize_query(&pub_id, redirect, "openid profile", &[]);
    let pub_consent = authorize_for_code(&h, &session, &pub_query).await;
    assert_eq!(
        pub_consent.status,
        StatusCode::FOUND,
        "{}",
        pub_consent.text()
    );
    let (pub_code, _) = code_from_location(&pub_consent.location());
    let pub_ok = token_form(
        &h,
        &[],
        &[
            ("grant_type", "authorization_code"),
            ("code", &pub_code),
            ("redirect_uri", redirect),
            ("code_verifier", PKCE_VERIFIER),
            ("client_id", &pub_id),
        ],
    )
    .await;
    assert_eq!(pub_ok.status, StatusCode::OK, "{}", pub_ok.text());
    // Missing PKCE is refused at authorize for public clients.
    let no_pkce = format!(
        "/authorize?response_type=code&client_id={pub_id}&redirect_uri={}&scope=openid&state=s",
        urlencode(redirect)
    );
    let refused = id_get(&h, &no_pkce, Some(&session)).await;
    assert_eq!(refused.status, StatusCode::FOUND);
    let loc = refused.location();
    assert!(loc.contains("error=invalid_request"), "{loc}");
    // Public client presenting a secret is refused.
    let pub_secret_refused = token_form(
        &h,
        &[],
        &[
            ("grant_type", "authorization_code"),
            ("code", "bogus"),
            ("redirect_uri", redirect),
            ("client_id", &pub_id),
            ("client_secret", "anything"),
        ],
    )
    .await;
    assert_eq!(pub_secret_refused.status, StatusCode::UNAUTHORIZED);
    h.finish().await;
}

#[tokio::test]
async fn group_restriction_denies_and_new_client_admits_nobody() {
    let h = Harness::new().await;
    let user_id = seed_user(&h, "denied@example.com", "Denied User").await;
    let allowed_group = store::create_group(&h.state.pool, "allowed").await.unwrap();
    let other_group = store::create_group(&h.state.pool, "other").await.unwrap();
    store::add_group_member(&h.state.pool, &allowed_group.id, &user_id)
        .await
        .unwrap();
    let session = seed_session(&h, &user_id).await;
    let redirect = "https://app.example/callback";

    // A new client with neither groups nor open_to_all admits nobody.
    let (closed_id, _) =
        create_test_client(&h, "Nobody", false, vec![redirect], vec![], false).await;
    let q = authorize_query(&closed_id, redirect, "openid", &[]);
    let res = id_get(&h, &format!("/authorize?{q}"), Some(&session)).await;
    assert_eq!(res.status, StatusCode::FOUND);
    assert!(
        res.location().contains("error=access_denied"),
        "{}",
        res.location()
    );

    // A client restricted to another group also denies.
    let (other_id, _) = create_test_client(
        &h,
        "Other",
        false,
        vec![redirect],
        vec![&other_group.id],
        false,
    )
    .await;
    let q = authorize_query(&other_id, redirect, "openid", &[]);
    let res = id_get(&h, &format!("/authorize?{q}"), Some(&session)).await;
    assert_eq!(res.status, StatusCode::FOUND);
    assert!(
        res.location().contains("error=access_denied"),
        "{}",
        res.location()
    );

    // The allowed group lets the same user in (consent page).
    let (ok_id, _) = create_test_client(
        &h,
        "Allowed",
        false,
        vec![redirect],
        vec![&allowed_group.id],
        false,
    )
    .await;
    let q = authorize_query(&ok_id, redirect, "openid", &[]);
    let res = id_get(&h, &format!("/authorize?{q}"), Some(&session)).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert!(res.text().contains("Authorize Allowed"));
    h.finish().await;
}

#[tokio::test]
async fn wildcard_redirect_matching_accepts_and_rejects() {
    let h = Harness::new().await;
    let user_id = seed_user(&h, "wild@example.com", "Wild").await;
    let session = seed_session(&h, &user_id).await;
    let (client_id, _) = create_test_client(
        &h,
        "Wildcard App",
        false,
        vec!["https://*.example.com/callback"],
        vec![],
        true,
    )
    .await;
    let good_redirect = "https://a.b.example.com/callback";
    let q = authorize_query(&client_id, good_redirect, "openid", &[]);
    let res = id_get(&h, &format!("/authorize?{q}"), Some(&session)).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());

    let bad_redirect = "https://example.com/callback";
    let q = authorize_query(&client_id, bad_redirect, "openid", &[]);
    let res = id_get(&h, &format!("/authorize?{q}"), Some(&session)).await;
    assert_eq!(res.status, StatusCode::OK, "error page should not redirect");
    assert!(res.text().contains("Sign-in failed"));
    assert!(res.location().is_empty());

    let evil = "https://evil.example.net/callback";
    let q = authorize_query(&client_id, evil, "openid", &[]);
    let res = id_get(&h, &format!("/authorize?{q}"), Some(&session)).await;
    assert_eq!(res.status, StatusCode::OK);
    assert!(res.text().contains("Sign-in failed"));

    // Plain http to a non-loopback host is refused even if registered.
    let (http_id, _) = create_test_client(
        &h,
        "Http App",
        false,
        vec!["*://insecure.example.com/callback"],
        vec![],
        true,
    )
    .await;
    let q = authorize_query(
        &http_id,
        "http://insecure.example.com/callback",
        "openid",
        &[],
    );
    let res = id_get(&h, &format!("/authorize?{q}"), Some(&session)).await;
    assert_eq!(res.status, StatusCode::OK);
    assert!(res.text().contains("Sign-in failed"));

    // Admin rejects patterns Pocket ID won't save.
    seed_admin(&h).await;
    for bad in ["/callback", "javascript:alert(1)", "data:text/html,x"] {
        let (status, _) = admin_post(
            &h,
            "/identity/clients",
            json!({ "name": "Bad", "redirectUris": [bad] }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "pattern {bad}");
    }
    h.finish().await;
}

#[tokio::test]
async fn closed_signup_and_invitation_signup_with_passkey() {
    let h = Harness::new().await;
    // Closed by default: open registration refuses before any ceremony.
    let res = id_post_json(
        &h,
        "/identity/register/options",
        None,
        json!({ "email": "new@example.com", "name": "New" }),
    )
    .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    assert_eq!(res.json()["error"], "signup_closed");

    // Admin creates a group and an invitation bound to that group.
    seed_admin(&h).await;
    let (gstatus, group) = admin_post(&h, "/identity/groups", json!({ "name": "staff" })).await;
    assert_eq!(gstatus, StatusCode::CREATED, "{group}");
    let group_id = group["id"].as_str().unwrap().to_string();
    let (istatus, inv) = admin_post(
        &h,
        "/identity/invitations",
        json!({ "email": "invitee@example.com", "name": "Invitee", "groups": [group_id] }),
    )
    .await;
    assert_eq!(istatus, StatusCode::CREATED, "{inv}");
    let token = inv["token"].as_str().unwrap().to_string();
    assert!(inv["inviteUrl"]
        .as_str()
        .unwrap()
        .starts_with(&format!("{ID_ORIGIN}/signup#")));

    // Register options with the invitation token.
    let opts = id_post_json(
        &h,
        "/identity/register/options",
        None,
        json!({ "invite_token": token }),
    )
    .await;
    assert_eq!(opts.status, StatusCode::OK, "{}", opts.text());
    let opts = opts.json();
    let challenge_id = opts["challenge_id"].as_str().unwrap().to_string();
    let challenge_b64 = opts["publicKey"]["challenge"].as_str().unwrap();
    let challenge = URL_SAFE_NO_PAD.decode(challenge_b64).unwrap();
    let auth = SoftAuth::p256();
    let (client_data, attestation) = auth.register("localhost", ID_ORIGIN, &challenge, None);
    let reg_cred = json!({
        "id": crate::authority::encode_cred_id(&auth.cred_id),
        "type": "public-key",
        "response": {
            "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
            "attestationObject": URL_SAFE_NO_PAD.encode(&attestation),
            "transports": ["internal"],
        }
    });
    let complete = id_post_json(
        &h,
        "/identity/register/complete",
        None,
        json!({
            "challenge_id": challenge_id,
            "invite_token": token,
            "credential": reg_cred,
        }),
    )
    .await;
    assert_eq!(complete.status, StatusCode::OK, "{}", complete.text());
    let user = &complete.json()["user"];
    assert_eq!(user["email"], "invitee@example.com");
    assert_eq!(user["name"], "Invitee");
    assert_eq!(user["groups"], json!(["staff"]));
    let cookie = complete
        .set_cookie()
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("__Host-noite_id_session=")
        .unwrap()
        .to_string();
    assert!(!cookie.is_empty());
    // Invitation is single-use.
    let replay = id_post_json(
        &h,
        "/identity/register/options",
        None,
        json!({ "invite_token": token }),
    )
    .await;
    assert_eq!(replay.status, StatusCode::BAD_REQUEST);
    assert_eq!(replay.json()["error"], "invalid_token");

    // The new passkey signs in through the passkey login ceremony.
    let opts = id_post_json(&h, "/identity/login/options", None, json!({})).await;
    assert_eq!(opts.status, StatusCode::OK);
    let opts = opts.json();
    let challenge_id = opts["challenge_id"].as_str().unwrap().to_string();
    let challenge = URL_SAFE_NO_PAD
        .decode(opts["publicKey"]["challenge"].as_str().unwrap())
        .unwrap();
    let (client_data, auth_data, sig) = auth.authenticate("localhost", ID_ORIGIN, &challenge, 1);
    let login = id_post_json(
        &h,
        "/identity/login/complete",
        None,
        json!({
            "challenge_id": challenge_id,
            "credential": {
                "id": crate::authority::encode_cred_id(&auth.cred_id),
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "authenticatorData": URL_SAFE_NO_PAD.encode(&auth_data),
                    "signature": URL_SAFE_NO_PAD.encode(&sig),
                    "userHandle": URL_SAFE_NO_PAD.encode(user["id"].as_str().unwrap().as_bytes()),
                }
            }
        }),
    )
    .await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.text());
    assert!(login.set_cookie().contains("__Host-noite_id_session="));

    // Account page shows the connected/won passkey metadata.
    let passkeys = id_get(&h, "/identity/passkeys", Some(&cookie)).await;
    assert_eq!(passkeys.status, StatusCode::OK);
    assert_eq!(passkeys.json()["passkeys"].as_array().unwrap().len(), 1);

    // Turning open sign-up on admits a direct registration options call.
    let (status, _) = h
        .rest(
            "PUT",
            "/api/v1/identity/settings/signup",
            Some(json!({ "open": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let open = id_post_json(
        &h,
        "/identity/register/options",
        None,
        json!({ "email": "open@example.com", "name": "Open" }),
    )
    .await;
    assert_eq!(open.status, StatusCode::OK, "{}", open.text());
    h.finish().await;
}

#[tokio::test]
async fn admin_api_manages_directory_clients_setting_and_signing_keys() {
    let h = Harness::new().await;
    seed_admin(&h).await;

    // User create/list/update/disable/enable/delete.
    let (status, user) = admin_post(
        &h,
        "/identity/users",
        json!({ "email": "admin-created@example.com", "name": "Created", "username": "created" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{user}");
    let user_id = user["id"].as_str().unwrap().to_string();
    let (status, updated) = admin_patch(
        &h,
        &format!("/identity/users/{user_id}"),
        json!({ "name": "Renamed" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["name"], "Renamed");
    let (status, _) = h.rest("GET", "/api/v1/identity/users", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) =
        admin_post(&h, &format!("/identity/users/{user_id}/disable"), json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        store::get_user(&h.state.pool, &user_id)
            .await
            .unwrap()
            .unwrap()
            .disabled
    );
    let (status, _) = admin_post(&h, &format!("/identity/users/{user_id}/enable"), json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !store::get_user(&h.state.pool, &user_id)
            .await
            .unwrap()
            .unwrap()
            .disabled
    );

    // Groups + memberships.
    let (status, group) = admin_post(&h, "/identity/groups", json!({ "name": "ops" })).await;
    assert_eq!(status, StatusCode::CREATED);
    let group_id = group["id"].as_str().unwrap().to_string();
    let (status, _) = admin_post(
        &h,
        &format!("/identity/groups/{group_id}/members"),
        json!({ "userId": user_id }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let members = h
        .rest(
            "GET",
            &format!("/api/v1/identity/groups/{group_id}/members"),
            None,
        )
        .await;
    assert_eq!(members.0, StatusCode::OK);
    assert_eq!(members.1["userIds"], json!([user_id]));
    let del = h
        .rest(
            "DELETE",
            &format!("/api/v1/identity/groups/{group_id}/members/{user_id}"),
            None,
        )
        .await;
    assert_eq!(del.0, StatusCode::OK);

    // Clients: create (secret shown once), rotate secret, delete.
    let (status, client) = admin_post(
        &h,
        "/identity/clients",
        json!({
            "name": "Console App",
            "redirectUris": ["https://console.example/callback"],
            "allowedGroups": [group_id],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{client}");
    let client_id = client["id"].as_str().unwrap().to_string();
    let first_secret = client["secret"].as_str().unwrap().to_string();
    let listed = h.rest("GET", "/api/v1/identity/clients", None).await;
    assert!(listed.1.as_array().unwrap()[0].get("secret").is_none());
    let (status, rotated) = admin_post(
        &h,
        &format!("/identity/clients/{client_id}/rotate-secret"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let new_secret = rotated["secret"].as_str().unwrap().to_string();
    assert_ne!(new_secret, first_secret);
    // The rotated secret is what the token endpoint accepts.
    let stored = store::get_client(&h.state.pool, &client_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.secret_hash.as_deref(),
        Some(store::digest(&new_secret).as_str())
    );
    let (status, _) = h
        .rest(
            "DELETE",
            &format!("/api/v1/identity/clients/{client_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Sign-up setting.
    let initial = h
        .rest("GET", "/api/v1/identity/settings/signup", None)
        .await;
    assert_eq!(initial.1["open"], false);
    let (status, updated) = h
        .rest(
            "PUT",
            "/api/v1/identity/settings/signup",
            Some(json!({ "open": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["open"], true);

    // Signing keys list + rotate publishes a new kid.
    let keys = h.rest("GET", "/api/v1/identity/signing-keys", None).await;
    assert_eq!(keys.0, StatusCode::OK);
    let before = keys.1.as_array().unwrap().len();
    let (status, rotated) = admin_post(&h, "/identity/signing-keys/rotate", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    let keys = h.rest("GET", "/api/v1/identity/signing-keys", None).await;
    assert_eq!(keys.1.as_array().unwrap().len(), before + 1);

    // Non-admin grant is refused.
    let token = crate::authority::mint_bearer();
    let now = crate::models::now_iso();
    sqlx::query("INSERT INTO principal (id, kind, created_at) VALUES ('reader', 'ci', ?)")
        .bind(&now)
        .execute(&h.state.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO grant (id, principal_id, token_digest, scopes, resource_type, created_at) \
         VALUES ('reader-grant', 'reader', ?, '[\"instance:audit\"]', 'instance', ?)",
    )
    .bind(crate::authority::bearer_digest(&token))
    .bind(&now)
    .execute(&h.state.pool)
    .await
    .unwrap();
    let res = req(
        &h,
        "GET",
        "/api/v1/identity/users",
        Some("api.localhost:9080"),
        &[("authorization", &format!("Bearer {token}"))],
        None,
    )
    .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);

    // Delete user last (after membership removal).
    let (status, _) = h
        .rest("DELETE", &format!("/api/v1/identity/users/{user_id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    h.finish().await;
}

#[tokio::test]
async fn email_login_code_round_trips_through_configured_smtp() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let _lock = crate::config::ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let keys = [
        "NOITE_SMTP_HOST",
        "NOITE_SMTP_PORT",
        "NOITE_SMTP_SECURITY",
        "NOITE_SMTP_USERNAME",
        "NOITE_SMTP_PASSWORD",
        "NOITE_EMAIL_DOMAIN",
    ];
    let saved: Vec<(String, Option<String>)> = keys
        .iter()
        .map(|k| ((*k).to_string(), std::env::var(k).ok()))
        .collect();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (rd, mut wr) = stream.into_split();
        let mut lines = BufReader::new(rd).lines();
        wr.write_all(b"220 test ESMTP\r\n").await.unwrap();
        let mut data = String::new();
        let mut in_data = false;
        while let Some(line) = lines.next_line().await.expect("smtp line") {
            if in_data {
                if line == "." {
                    wr.write_all(b"250 queued\r\n").await.unwrap();
                    let _ = tx.send(data);
                    break;
                }
                data.push_str(&line);
                data.push('\n');
                continue;
            }
            let upper = line.to_ascii_uppercase();
            if upper.starts_with("EHLO") {
                wr.write_all(b"250-test\r\n250 AUTH PLAIN\r\n")
                    .await
                    .unwrap();
            } else if upper.starts_with("AUTH") {
                wr.write_all(b"235 2.7.0 ok\r\n").await.unwrap();
            } else if upper == "DATA" {
                wr.write_all(b"354 go ahead\r\n").await.unwrap();
                in_data = true;
            } else if upper.starts_with("QUIT") {
                wr.write_all(b"221 bye\r\n").await.unwrap();
                break;
            } else {
                wr.write_all(b"250 ok\r\n").await.unwrap();
            }
            wr.flush().await.unwrap();
        }
    });
    std::env::set_var("NOITE_SMTP_HOST", "127.0.0.1");
    std::env::set_var("NOITE_SMTP_PORT", port.to_string());
    std::env::set_var("NOITE_SMTP_SECURITY", "none");
    std::env::remove_var("NOITE_SMTP_USERNAME");
    std::env::remove_var("NOITE_SMTP_PASSWORD");
    std::env::set_var("NOITE_EMAIL_DOMAIN", "mail.example.com");

    let h = Harness::new().await;
    let user_id = seed_user(&h, "code@example.com", "Code User").await;
    let request = id_post_json(
        &h,
        "/identity/email/request",
        None,
        json!({ "email": "code@example.com" }),
    )
    .await;
    assert_eq!(request.status, StatusCode::OK, "{}", request.text());
    assert_eq!(request.json()["ok"], true);
    let message = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
        .await
        .expect("smtp delivery timed out")
        .expect("smtp captured message");
    assert!(
        message.contains("From: noreply@mail.example.com"),
        "{message}"
    );
    assert!(message.contains("To: code@example.com"), "{message}");
    let code = message
        .split(|c: char| !c.is_ascii_digit())
        .filter(|digits| digits.len() == 6)
        .next()
        .expect("six-digit login code in email")
        .to_string();

    let finished = id_post_json(
        &h,
        "/identity/email/complete",
        None,
        json!({ "email": "code@example.com", "code": code }),
    )
    .await;
    assert_eq!(finished.status, StatusCode::OK, "{}", finished.text());
    assert_eq!(finished.json()["user"]["id"], user_id);
    let cookie = finished
        .set_cookie()
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("__Host-noite_id_session=")
        .unwrap()
        .to_string();
    let me = id_get(&h, "/identity/me", Some(&cookie)).await;
    assert_eq!(me.status, StatusCode::OK);
    assert_eq!(me.json()["user"]["id"], user_id);
    // The code is single use.
    let replay = id_post_json(
        &h,
        "/identity/email/complete",
        None,
        json!({ "email": "code@example.com", "code": code }),
    )
    .await;
    assert_eq!(replay.status, StatusCode::UNAUTHORIZED);
    h.finish().await;
    for (k, v) in saved {
        match v {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
}
