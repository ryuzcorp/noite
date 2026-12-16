use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use crate::api::tests::Harness;

use super::store;

fn encode_cred_id(raw: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

async fn seed_user(h: &Harness, email: &str, name: &str) -> String {
    store::create_user(&h.state.pool, email, true, "", name)
        .await
        .expect("seed identity user")
        .id
}

async fn seed_session(h: &Harness, user_id: &str) -> String {
    let mut conn = h.state.pool.acquire().await.expect("acquire");
    let (_, token) = store::create_session(&mut conn, user_id, store::AUTH_PASSKEY)
        .await
        .expect("identity session");
    token
}

async fn set_session_created_at(h: &Harness, token: &str, created_at: &str) {
    sqlx::query("UPDATE identity_session SET created_at = ? WHERE token_digest = ?")
        .bind(created_at)
        .bind(store::digest(token))
        .execute(&h.state.pool)
        .await
        .expect("backdate session");
}

fn signed_handoff_state(h: &Harness, return_to: &str, max_age: Option<u64>) -> String {
    let master = h.state.config.require_master_key().expect("master key");
    crate::authority::operator::create_handoff_state(master, "signin", return_to, max_age)
        .expect("handoff state")
        .0
}

/// Harness configured with the runner's shared SMTP transport pointing at a
/// loopback test sink (plaintext is allowed for loopback only).
async fn smtp_harness(port: u16) -> Harness {
    Harness::with_config(|cfg| {
        cfg.void_proxy = crate::config::VoidProxyConfig {
            email_domain: "mail.example.com".into(),
            smtp_host: "127.0.0.1".into(),
            smtp_port: Some(port),
            smtp_security: crate::config::SmtpSecurity::None,
            ..crate::config::VoidProxyConfig::default()
        };
    })
    .await
}

/// Extract the login/verification code from the identity message body line.
/// Never scan the whole MIME document: the shared transport's random UUID
/// `Message-ID` can contain a six-digit run and race the real code.
fn smtp_code_from_body(message: &str) -> String {
    const MARKER: &str = "Your Noite ID sign-in code is ";
    let line = message
        .lines()
        .find(|line| line.contains(MARKER))
        .unwrap_or_else(|| panic!("code line missing in mail: {message}"));
    let tail = line.split_once(MARKER).map(|(_, tail)| tail).unwrap_or("");
    let code: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    assert_eq!(code.len(), 6, "malformed code line: {line}");
    code
}

#[test]
fn smtp_code_extraction_ignores_random_message_id_digits() {
    let message = "From: noreply@mail.example.com\r\n\
Message-ID: <123456789012@mail.example.com>\r\n\
Subject: Your Noite ID sign-in code\r\n\
\r\n\
Your Noite ID sign-in code is 654321.\r\n";
    assert_eq!(smtp_code_from_body(message), "654321");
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
    assert!(identity.email_verified);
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
    assert_eq!(resolved.email, "grace@example.com");
    assert!(resolved.email_verified);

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
    let mut conn = h.state.pool.acquire().await.unwrap();
    store::save_edge_consent(&mut conn, &user_id, &app.id, "myapp.localhost")
        .await
        .unwrap();
    drop(conn);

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
    let original_assertion = (chrono::Utc::now() - chrono::Duration::hours(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    set_session_created_at(&h, &session, &original_assertion).await;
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
    let auth_time = claims["auth_time"].as_i64().expect("auth_time claim");
    let expected_auth_time = crate::models::parse_time(&original_assertion)
        .expect("assertion time")
        .timestamp();
    assert_eq!(auth_time, expected_auth_time);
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
    let refreshed_id_token = refreshed_json["id_token"]
        .as_str()
        .expect("refreshed ID token");
    let refreshed_claims =
        super::jwt::verify_jwt(&jwks_after, refreshed_id_token).expect("refreshed ID verifies");
    assert_eq!(
        refreshed_claims["auth_time"],
        json!(auth_time),
        "refresh keeps the original assertion time"
    );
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
    assert_eq!(opts["publicKey"]["rp"]["id"], "id.localhost");
    let challenge_b64 = opts["publicKey"]["challenge"].as_str().unwrap();
    let challenge = URL_SAFE_NO_PAD.decode(challenge_b64).unwrap();
    let auth = SoftAuth::p256();
    let (client_data, attestation) = auth.register("id.localhost", ID_ORIGIN, &challenge, None);
    let reg_cred = json!({
        "id": encode_cred_id(&auth.cred_id),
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
    assert_eq!(user["email_verified"], true);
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
    assert_eq!(opts["publicKey"]["rpId"], "id.localhost");
    let challenge_id = opts["challenge_id"].as_str().unwrap().to_string();
    let challenge = URL_SAFE_NO_PAD
        .decode(opts["publicKey"]["challenge"].as_str().unwrap())
        .unwrap();
    let (client_data, auth_data, sig) = auth.authenticate("id.localhost", ID_ORIGIN, &challenge, 1);
    let login = id_post_json(
        &h,
        "/identity/login/complete",
        None,
        json!({
            "challenge_id": challenge_id,
            "credential": {
                "id": encode_cred_id(&auth.cred_id),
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

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel::<()>();
    let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel::<()>();
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let _ = accepted_tx.send(());
        let _ = proceed_rx.await;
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
    let h = smtp_harness(port).await;
    let user_id = seed_user(&h, "code@example.com", "Code User").await;
    // The request must answer before SMTP delivers: its socket has not even
    // been greeted yet.
    let request = tokio::time::timeout(
        std::time::Duration::from_millis(400),
        id_post_json(
            &h,
            "/identity/email/request",
            None,
            json!({ "email": "code@example.com" }),
        ),
    )
    .await
    .expect("email request waited for SMTP");
    assert_eq!(request.status, StatusCode::OK, "{}", request.text());
    assert_eq!(request.json()["ok"], true);
    tokio::time::timeout(std::time::Duration::from_secs(2), accepted_rx)
        .await
        .expect("smtp connection")
        .expect("smtp accept signal");
    let _ = proceed_tx.send(());
    let message = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
        .await
        .expect("smtp delivery timed out")
        .expect("smtp captured message");
    assert!(
        message.contains("From: noreply@mail.example.com"),
        "{message}"
    );
    assert!(message.contains("To: code@example.com"), "{message}");
    assert!(
        message.contains("Subject: Your Noite ID sign-in code"),
        "{message}"
    );
    let reserved = message
        .lines()
        .find_map(|line| line.strip_prefix("From: "))
        .and_then(|address| address.split_once('@').map(|(local, _)| local.to_string()))
        .expect("From header");
    assert!(crate::email::local_part_reserved(&reserved), "{message}");
    // Identity mail bypasses the project email quota/log tables.
    let project_mail_log: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM email_log")
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
    let project_mail_limit: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM email_limit")
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
    assert_eq!(project_mail_log.0, 0);
    assert_eq!(project_mail_limit.0, 0);
    let code = smtp_code_from_body(&message);

    let finished = id_post_json(
        &h,
        "/identity/email/complete",
        None,
        json!({ "email": "code@example.com", "code": code }),
    )
    .await;
    assert_eq!(finished.status, StatusCode::OK, "{}", finished.text());
    assert_eq!(finished.json()["user"]["id"], user_id);
    assert_eq!(finished.json()["user"]["email_verified"], true);
    let cookie = finished
        .set_cookie()
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("__Host-noite_id_session=")
        .unwrap()
        .to_string();
    assert_eq!(
        store::load_session(&h.state.pool, &cookie)
            .await
            .unwrap()
            .expect("email session")
            .auth_method,
        store::AUTH_EMAIL_CODE
    );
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
}

async fn id_post_json_as(
    h: &Harness,
    path: &str,
    cookie: Option<&str>,
    ip: &str,
    body: Value,
) -> Resp {
    let mut headers: Vec<(&str, &str)> = vec![
        ("content-type", "application/json"),
        ("origin", ID_ORIGIN),
        ("x-noite-client-ip", ip),
    ];
    let cookie_header = cookie.map(|c| format!("{}={}", store::SESSION_COOKIE, c));
    if let Some(c) = cookie_header.as_deref() {
        headers.push(("cookie", c));
    }
    let payload = body.to_string();
    req(h, "POST", path, Some(ID_HOST), &headers, Some(&payload)).await
}

async fn mint_test_id_token(h: &Harness, user_id: &str, client_id: &str) -> String {
    let master = h.state.config.require_master_key().unwrap();
    let key = super::jwt::ensure_signing_key(&h.state.pool, master)
        .await
        .unwrap();
    let now = chrono::Utc::now().timestamp();
    super::jwt::sign_jwt(
        &key,
        &json!({
            "iss": ID_ORIGIN,
            "sub": user_id,
            "aud": client_id,
            "iat": now,
            "exp": now + 3600,
        }),
    )
    .unwrap()
}

#[tokio::test]
async fn redirect_candidates_refuse_backslash_userinfo_encoded_separators() {
    let h = Harness::new().await;
    let user_id = seed_user(&h, "redir@example.com", "Redir").await;
    let session = seed_session(&h, &user_id).await;
    let (exact_id, _) = create_test_client(
        &h,
        "Photos",
        true,
        vec!["https://photos.example.com/callback"],
        vec![],
        true,
    )
    .await;
    let (wild_id, _) = create_test_client(
        &h,
        "Wild",
        true,
        vec!["https://*.example.com/cb"],
        vec![],
        true,
    )
    .await;

    // Userinfo trick: `evil.example\@photos.example.com` parses as host
    // `photos.example.com` with username `evil.example\` in WHATWG URL, but
    // our strict matcher refuses candidates carrying a backslash/userinfo.
    for (client, candidate) in [
        (
            &exact_id,
            "https://evil.example\\@photos.example.com/callback",
        ),
        (
            &exact_id,
            "https://evil.example%5c@photos.example.com/callback",
        ),
        (&wild_id, "https://evil.example\\.example.com/cb"),
    ] {
        let q = authorize_query(client, candidate, "openid", &[]);
        let res = id_get(&h, &format!("/authorize?{q}"), Some(&session)).await;
        assert_eq!(res.status, StatusCode::OK, "{}", res.text());
        assert!(
            res.text().contains("Sign-in failed"),
            "{} {:?}",
            candidate,
            res.text()
        );
        assert!(res.location().is_empty(), "{candidate} redirected");
    }

    // The legitimate exact redirect still reaches consent.
    let q = authorize_query(
        &exact_id,
        "https://photos.example.com/callback",
        "openid",
        &[],
    );
    let ok = id_get(&h, &format!("/authorize?{q}"), Some(&session)).await;
    assert_eq!(ok.status, StatusCode::OK);
    assert!(ok.text().contains("Authorize"), "{}", ok.text());
    h.finish().await;
}

#[tokio::test]
async fn edge_authorize_first_use_consents_and_account_can_disconnect() {
    let h = Harness::new().await;
    let app = h.seed_app("consentapp").await;
    let user_id = seed_user(&h, "consent@example.com", "Consent User").await;
    let session = seed_session(&h, &user_id).await;
    let return_to = "http://consentapp.localhost:9080/after";
    let path = format!(
        "/edge/authorize?project={}&return_to={}&state=s1",
        app.id,
        urlencode(return_to)
    );

    let first = id_get(&h, &path, Some(&session)).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    assert!(first.location().is_empty());
    assert!(first.text().contains("consentapp"), "{}", first.text());
    assert!(first.text().contains("/edge/consent"), "{}", first.text());

    let form = format!(
        "project={}&return_to={}&state=s1&decision=allow",
        urlencode(&app.id),
        urlencode(return_to)
    );
    let cookie_header = format!("{}={session}", store::SESSION_COOKIE);
    let allow = req(
        &h,
        "POST",
        "/edge/consent",
        Some(ID_HOST),
        &[
            ("content-type", "application/x-www-form-urlencoded"),
            ("origin", ID_ORIGIN),
            ("cookie", &cookie_header),
        ],
        Some(&form),
    )
    .await;
    assert_eq!(allow.status, StatusCode::FOUND, "{}", allow.text());
    let callback = reqwest::Url::parse(&allow.location()).unwrap();
    assert_eq!(callback.path(), "/__noite/auth/callback");
    let mut code = String::new();
    for (k, v) in callback.query_pairs() {
        if k == "code" {
            code = v.to_string();
        }
    }
    let redeemed = super::edge::redeem_code(&h.state.pool, &code, &app.id, "consentapp.localhost")
        .await
        .unwrap()
        .expect("consent callback code redeems");
    assert_eq!(redeemed.user_id, user_id);

    // A second authorize skips consent and redirects directly.
    let second = id_get(&h, &path, Some(&session)).await;
    assert_eq!(second.status, StatusCode::FOUND, "{}", second.text());

    // Account page exposes the connected project and can revoke it.
    let me = id_get(&h, "/identity/me", Some(&session)).await;
    assert_eq!(me.status, StatusCode::OK);
    let projects = me.json()["projects"].as_array().unwrap().clone();
    assert_eq!(projects.len(), 1, "{projects:?}");
    assert_eq!(projects[0]["project_id"], app.id);
    assert_eq!(projects[0]["host"], "consentapp.localhost");

    let disconnect = req(
        &h,
        "POST",
        &format!("/identity/projects/{}/disconnect", app.id),
        Some(ID_HOST),
        &[("origin", ID_ORIGIN), ("cookie", &cookie_header)],
        None,
    )
    .await;
    assert_eq!(disconnect.status, StatusCode::OK, "{}", disconnect.text());
    assert_eq!(disconnect.json()["ok"], true);

    // Consent is required again after disconnect.
    let third = id_get(&h, &path, Some(&session)).await;
    assert_eq!(third.status, StatusCode::OK, "{}", third.text());
    assert!(third.text().contains("/edge/consent"), "{}", third.text());
    h.finish().await;
}

#[tokio::test]
async fn identity_and_operator_hosts_are_separated() {
    let h = Harness::new().await;
    seed_admin(&h).await;
    let token = crate::api::tests::TOKEN;

    // Identity surfaces answer on id.<base> and 404 on api.<base>.
    let ok = id_get(&h, "/.well-known/openid-configuration", None).await;
    assert_eq!(ok.status, StatusCode::OK);
    let wrong = req(
        &h,
        "GET",
        "/.well-known/openid-configuration",
        Some("api.localhost:9080"),
        &[],
        None,
    )
    .await;
    assert_eq!(wrong.status, StatusCode::NOT_FOUND);
    let ok = id_get(&h, "/signin", None).await;
    assert_eq!(ok.status, StatusCode::OK);
    let wrong = req(&h, "GET", "/signin", Some("api.localhost:9080"), &[], None).await;
    assert_eq!(wrong.status, StatusCode::NOT_FOUND);

    // Operator surfaces answer on api.<base> and 404 on id.<base>.
    let ok = req(
        &h,
        "GET",
        "/api/v1/openapi.json",
        Some("api.localhost:9080"),
        &[],
        None,
    )
    .await;
    assert_eq!(ok.status, StatusCode::OK);
    let wrong = req(&h, "GET", "/api/v1/openapi.json", Some(ID_HOST), &[], None).await;
    assert_eq!(wrong.status, StatusCode::NOT_FOUND);
    let auth = format!("Bearer {token}");
    let wrong = req(
        &h,
        "GET",
        "/api/v1/identity/users",
        Some(ID_HOST),
        &[("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(wrong.status, StatusCode::NOT_FOUND);
    let ok = req(
        &h,
        "GET",
        "/api/v1/identity/users",
        Some("api.localhost:9080"),
        &[("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(ok.status, StatusCode::OK);
    h.finish().await;
}

#[tokio::test]
async fn logout_requires_confirmation_or_matching_id_token_hint() {
    let h = Harness::new().await;
    let user_id = seed_user(&h, "logout@example.com", "Logout User").await;
    let other_id = seed_user(&h, "other@example.com", "Other User").await;
    let (client_id, _) = create_test_client(
        &h,
        "Logout App",
        true,
        vec!["https://app.example/cb"],
        vec![],
        true,
    )
    .await;
    let cookie_header = |session: &str| format!("{}={session}", store::SESSION_COOKIE);

    // Plain GET renders a confirmation and leaves the session live.
    let session = seed_session(&h, &user_id).await;
    let res = id_get(
        &h,
        &format!("/logout?client_id={client_id}"),
        Some(&session),
    )
    .await;
    assert_eq!(res.status, StatusCode::OK);
    assert!(
        res.text().contains("Sign out of Noite ID?"),
        "{}",
        res.text()
    );
    assert!(res.location().is_empty());
    let me = id_get(&h, "/identity/me", Some(&session)).await;
    assert_eq!(me.status, StatusCode::OK);

    // A hint for another user does not authorize sign-out.
    let other_hint = mint_test_id_token(&h, &other_id, &client_id).await;
    let res = id_get(
        &h,
        &format!("/logout?id_token_hint={}", urlencode(&other_hint)),
        Some(&session),
    )
    .await;
    assert_eq!(res.status, StatusCode::OK);
    let me = id_get(&h, "/identity/me", Some(&session)).await;
    assert_eq!(me.status, StatusCode::OK);

    // A matching hint signs out.
    let hint = mint_test_id_token(&h, &user_id, &client_id).await;
    let res = id_get(
        &h,
        &format!("/logout?id_token_hint={}", urlencode(&hint)),
        Some(&session),
    )
    .await;
    assert_eq!(res.status, StatusCode::FOUND);
    assert!(res.location().ends_with("/signin"));
    assert!(res.set_cookie().contains("Max-Age=0"));
    let me = id_get(&h, "/identity/me", Some(&session)).await;
    assert_eq!(me.status, StatusCode::UNAUTHORIZED);

    // POST without Origin/Sec-Fetch-Site is refused.
    let session = seed_session(&h, &user_id).await;
    let res = req(
        &h,
        "POST",
        "/identity/logout",
        Some(ID_HOST),
        &[("cookie", &cookie_header(&session))],
        None,
    )
    .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    let me = id_get(&h, "/identity/me", Some(&session)).await;
    assert_eq!(me.status, StatusCode::OK);

    // Same-origin POST signs out; Sec-Fetch-Site works when Origin is absent.
    let res = req(
        &h,
        "POST",
        "/identity/logout",
        Some(ID_HOST),
        &[
            ("cookie", &cookie_header(&session)),
            ("sec-fetch-site", "same-origin"),
        ],
        None,
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert_eq!(res.json()["ok"], true);
    let me = id_get(&h, "/identity/me", Some(&session)).await;
    assert_eq!(me.status, StatusCode::UNAUTHORIZED);

    let session = seed_session(&h, &user_id).await;
    let res = req(
        &h,
        "POST",
        "/identity/logout",
        Some(ID_HOST),
        &[("cookie", &cookie_header(&session)), ("origin", ID_ORIGIN)],
        None,
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    h.finish().await;
}

#[tokio::test]
async fn end_session_requires_confirmation_and_validates_logout_redirect() {
    let h = Harness::new().await;
    let user_id = seed_user(&h, "end@example.com", "End User").await;
    seed_admin(&h).await;
    let (status, client) = admin_post(
        &h,
        "/identity/clients",
        json!({
            "name": "End App",
            "public": true,
            "redirectUris": ["https://app.example/cb"],
            "postLogoutRedirectUris": ["https://app.example/done"],
            "allowedGroups": [],
            "openToAll": true,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{client}");
    let client_id = client["id"].as_str().unwrap().to_string();

    let session = seed_session(&h, &user_id).await;
    // Without a hint, logout requires confirmation and keeps the session.
    let res = id_get(
        &h,
        &format!(
            "/end_session?client_id={client_id}&post_logout_redirect_uri={}&state=s",
            urlencode("https://app.example/done")
        ),
        Some(&session),
    )
    .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    assert!(res.location().is_empty());
    let me = id_get(&h, "/identity/me", Some(&session)).await;
    assert_eq!(me.status, StatusCode::OK);

    // A matching hint signs out, but an unregistered backslash redirect never
    // becomes the Location; it falls back to the identity origin.
    let hint = mint_test_id_token(&h, &user_id, &client_id).await;
    let evil = "https://evil.example\\@app.example/done";
    let res = id_get(
        &h,
        &format!(
            "/end_session?id_token_hint={}&client_id={client_id}&post_logout_redirect_uri={}&state=s",
            urlencode(&hint),
            urlencode(evil)
        ),
        Some(&session),
    )
    .await;
    assert_eq!(res.status, StatusCode::FOUND, "{}", res.text());
    assert_eq!(res.location(), format!("{ID_ORIGIN}/?logged_out=1"));
    let me = id_get(&h, "/identity/me", Some(&session)).await;
    assert_eq!(me.status, StatusCode::UNAUTHORIZED);

    // Registered logout redirect works and carries state.
    let session = seed_session(&h, &user_id).await;
    let res = id_get(
        &h,
        &format!(
            "/end_session?id_token_hint={}&client_id={client_id}&post_logout_redirect_uri={}&state=s",
            urlencode(&hint),
            urlencode("https://app.example/done")
        ),
        Some(&session),
    )
    .await;
    assert_eq!(res.status, StatusCode::FOUND, "{}", res.text());
    assert_eq!(res.location(), "https://app.example/done?state=s");
    let me = id_get(&h, "/identity/me", Some(&session)).await;
    assert_eq!(me.status, StatusCode::UNAUTHORIZED);

    // Confirmation form: cross-origin is refused, same-origin signs out.
    let session = seed_session(&h, &user_id).await;
    let cookie_header = format!("{}={session}", store::SESSION_COOKIE);
    let form = format!(
        "confirm=1&client_id={client_id}&post_logout_redirect_uri={}&state=s",
        urlencode("https://app.example/done")
    );
    let res = req(
        &h,
        "POST",
        "/end_session",
        Some(ID_HOST),
        &[
            ("content-type", "application/x-www-form-urlencoded"),
            ("cookie", &cookie_header),
        ],
        Some(&form),
    )
    .await;
    assert_eq!(res.status, StatusCode::FORBIDDEN, "{}", res.text());
    let me = id_get(&h, "/identity/me", Some(&session)).await;
    assert_eq!(me.status, StatusCode::OK);

    let res = req(
        &h,
        "POST",
        "/end_session",
        Some(ID_HOST),
        &[
            ("content-type", "application/x-www-form-urlencoded"),
            ("origin", ID_ORIGIN),
            ("cookie", &cookie_header),
        ],
        Some(&form),
    )
    .await;
    assert_eq!(res.status, StatusCode::FOUND, "{}", res.text());
    assert_eq!(res.location(), "https://app.example/done?state=s");
    let me = id_get(&h, "/identity/me", Some(&session)).await;
    assert_eq!(me.status, StatusCode::UNAUTHORIZED);
    h.finish().await;
}

#[tokio::test]
async fn email_code_attempts_burn_codes_and_rate_limits_apply() {
    let h = Harness::new().await;

    // Per-target budget: 3 requests / 15 min for the same email.
    for attempt in 1..=4 {
        let res = id_post_json_as(
            &h,
            "/identity/email/request",
            None,
            "203.0.113.30",
            json!({ "email": "limit@example.com" }),
        )
        .await;
        if attempt == 4 {
            assert_eq!(res.status, StatusCode::TOO_MANY_REQUESTS, "{}", res.text());
            assert!(!res.header("retry-after").is_empty());
        } else {
            assert_ne!(res.status, StatusCode::TOO_MANY_REQUESTS);
        }
    }

    // Per-IP budget on requests: 10 / min across different targets.
    for attempt in 1..=11 {
        let res = id_post_json_as(
            &h,
            "/identity/email/request",
            None,
            "203.0.113.31",
            json!({ "email": format!("ip-{attempt}@example.com") }),
        )
        .await;
        if attempt == 11 {
            assert_eq!(res.status, StatusCode::TOO_MANY_REQUESTS, "{}", res.text());
        } else {
            assert_ne!(res.status, StatusCode::TOO_MANY_REQUESTS);
        }
    }

    // Per-IP budget on verification attempts: 10 / min.
    for attempt in 1..=11 {
        let res = id_post_json_as(
            &h,
            "/identity/email/complete",
            None,
            "203.0.113.32",
            json!({ "email": "nobody@example.com", "code": "000000" }),
        )
        .await;
        if attempt == 11 {
            assert_eq!(res.status, StatusCode::TOO_MANY_REQUESTS, "{}", res.text());
        } else {
            assert_eq!(res.status, StatusCode::UNAUTHORIZED, "attempt {attempt}");
        }
    }

    // Five wrong guesses burn the live code and lock further guesses per user.
    let burn_id = seed_user(&h, "burn@example.com", "Burn User").await;
    let live = store::issue_email_code(&h.state.pool, &burn_id)
        .await
        .unwrap();
    for _ in 0..5 {
        let res = id_post_json_as(
            &h,
            "/identity/email/complete",
            None,
            "203.0.113.33",
            json!({ "email": "burn@example.com", "code": "999999" }),
        )
        .await;
        assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{}", res.text());
    }
    let consumed: Option<(Option<String>,)> = sqlx::query_as(
        "SELECT consumed_at FROM identity_email_code WHERE user_id = ? ORDER BY rowid DESC LIMIT 1",
    )
    .bind(&burn_id)
    .fetch_optional(&h.state.pool)
    .await
    .unwrap();
    assert!(
        consumed.and_then(|r| r.0).is_some(),
        "five misses must burn the live code"
    );
    // Even a fresh code is refused while the per-user window is locked.
    let _ = live;
    let fresh = store::issue_email_code(&h.state.pool, &burn_id)
        .await
        .unwrap();
    let locked = id_post_json_as(
        &h,
        "/identity/email/complete",
        None,
        "203.0.113.34",
        json!({ "email": "burn@example.com", "code": fresh }),
    )
    .await;
    assert_eq!(locked.status, StatusCode::UNAUTHORIZED, "{}", locked.text());

    // Only the newest code is accepted; an earlier code does not consume it.
    let old_id = seed_user(&h, "old@example.com", "Old User").await;
    let old_code = store::issue_email_code(&h.state.pool, &old_id)
        .await
        .unwrap();
    let new_code = store::issue_email_code(&h.state.pool, &old_id)
        .await
        .unwrap();
    let stale = id_post_json_as(
        &h,
        "/identity/email/complete",
        None,
        "203.0.113.35",
        json!({ "email": "old@example.com", "code": old_code }),
    )
    .await;
    assert_eq!(stale.status, StatusCode::UNAUTHORIZED, "{}", stale.text());
    let ok = id_post_json_as(
        &h,
        "/identity/email/complete",
        None,
        "203.0.113.35",
        json!({ "email": "old@example.com", "code": new_code }),
    )
    .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.text());
    h.finish().await;
}

#[tokio::test]
async fn unverified_email_is_hidden_from_edge_identity_until_verified() {
    let h = Harness::new().await;
    let user = store::create_user(&h.state.pool, "typed@example.com", false, "", "Typed User")
        .await
        .unwrap();
    let user_id = user.id.clone();
    let session = seed_session(&h, &user_id).await;
    let app = h.seed_app("typedapp").await;

    let code = super::edge::mint_edge_code(&h.state.pool, &user_id, &app.id, "typedapp.localhost")
        .await
        .unwrap();
    let identity = super::edge::redeem_code(&h.state.pool, &code, &app.id, "typedapp.localhost")
        .await
        .unwrap()
        .unwrap();
    assert!(!identity.email_verified);
    assert_eq!(identity.email, "");

    // OIDC marks the claim unverified rather than claiming a verified email.
    let (client_id, secret) = create_test_client(
        &h,
        "Typed App",
        false,
        vec!["https://app.example/cb"],
        vec![],
        true,
    )
    .await;
    let secret = secret.expect("secret");
    let query = authorize_query(
        &client_id,
        "https://app.example/cb",
        "openid profile email groups",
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
            ("redirect_uri", "https://app.example/cb"),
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
    assert_eq!(userinfo.status, StatusCode::OK, "{}", userinfo.text());
    assert_eq!(userinfo.json()["email"], "typed@example.com");
    assert_eq!(userinfo.json()["email_verified"], false);

    // Verifying through the signed-in account flips edge and userinfo.
    let verify_code = store::issue_email_code(&h.state.pool, &user_id)
        .await
        .unwrap();
    let verify = id_post_json(
        &h,
        "/identity/email/verify",
        Some(&session),
        json!({ "code": verify_code }),
    )
    .await;
    assert_eq!(verify.status, StatusCode::OK, "{}", verify.text());
    assert_eq!(verify.json()["user"]["email_verified"], true);

    let code2 = super::edge::mint_edge_code(&h.state.pool, &user_id, &app.id, "typedapp.localhost")
        .await
        .unwrap();
    let verified = super::edge::redeem_code(&h.state.pool, &code2, &app.id, "typedapp.localhost")
        .await
        .unwrap()
        .unwrap();
    assert!(verified.email_verified);
    assert_eq!(verified.email, "typed@example.com");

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
    assert_eq!(userinfo.json()["email_verified"], true);
    h.finish().await;
}

#[tokio::test]
async fn open_signup_with_smtp_sends_verification_code_for_typed_email() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let (rd, mut wr) = stream.into_split();
            let mut lines = BufReader::new(rd).lines();
            wr.write_all(b"220 test ESMTP\r\n").await.unwrap();
            let mut data = String::new();
            let mut in_data = false;
            while let Some(line) = lines.next_line().await.expect("smtp line") {
                if in_data {
                    if line == "." {
                        wr.write_all(b"250 queued\r\n").await.unwrap();
                        wr.flush().await.unwrap();
                        let _ = tx.send(data.clone());
                        data.clear();
                        in_data = false;
                        continue;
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
        }
    });
    let h = smtp_harness(port).await;
    seed_admin(&h).await;
    let (status, _) = h
        .rest(
            "PUT",
            "/api/v1/identity/settings/signup",
            Some(json!({ "open": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let opts = id_post_json(
        &h,
        "/identity/register/options",
        None,
        json!({ "email": "signup@example.com", "name": "Signup" }),
    )
    .await;
    assert_eq!(opts.status, StatusCode::OK, "{}", opts.text());
    let opts = opts.json();
    let challenge_id = opts["challenge_id"].as_str().unwrap().to_string();
    let challenge = URL_SAFE_NO_PAD
        .decode(opts["publicKey"]["challenge"].as_str().unwrap())
        .unwrap();
    let auth = SoftAuth::p256();
    let (client_data, attestation) = auth.register("id.localhost", ID_ORIGIN, &challenge, None);
    let complete = id_post_json(
        &h,
        "/identity/register/complete",
        None,
        json!({
            "challenge_id": challenge_id,
            "email": "signup@example.com",
            "name": "Signup",
            "username": "",
            "credential": {
                "id": encode_cred_id(&auth.cred_id),
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "attestationObject": URL_SAFE_NO_PAD.encode(&attestation),
                    "transports": ["internal"],
                }
            }
        }),
    )
    .await;
    assert_eq!(complete.status, StatusCode::OK, "{}", complete.text());
    assert_eq!(complete.json()["email_verification_sent"], true);
    assert_eq!(complete.json()["user"]["email_verified"], false);
    let cookie = complete
        .set_cookie()
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("__Host-noite_id_session=")
        .unwrap()
        .to_string();
    let message = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("verification smtp timed out")
        .expect("verification email captured");
    assert!(message.contains("To: signup@example.com"), "{message}");
    let code = smtp_code_from_body(&message);
    let verify = id_post_json(
        &h,
        "/identity/email/verify",
        Some(&cookie),
        json!({ "code": code }),
    )
    .await;
    assert_eq!(verify.status, StatusCode::OK, "{}", verify.text());
    assert_eq!(verify.json()["user"]["email_verified"], true);
    h.finish().await;
}

#[tokio::test]
async fn email_code_login_on_unverified_account_drops_squatter_passkey_and_session() {
    let h = Harness::new().await;
    seed_admin(&h).await;
    let (status, _) = h
        .rest(
            "PUT",
            "/api/v1/identity/settings/signup",
            Some(json!({ "open": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Attacker registers the victim's email with their own passkey.
    let opts = id_post_json(
        &h,
        "/identity/register/options",
        None,
        json!({ "email": "alice@corp.example", "name": "Squatter" }),
    )
    .await;
    assert_eq!(opts.status, StatusCode::OK, "{}", opts.text());
    let opts = opts.json();
    let challenge_id = opts["challenge_id"].as_str().unwrap().to_string();
    let challenge = URL_SAFE_NO_PAD
        .decode(opts["publicKey"]["challenge"].as_str().unwrap())
        .unwrap();
    let auth = SoftAuth::p256();
    let (client_data, attestation) = auth.register("id.localhost", ID_ORIGIN, &challenge, None);
    let complete = id_post_json(
        &h,
        "/identity/register/complete",
        None,
        json!({
            "challenge_id": challenge_id,
            "email": "alice@corp.example",
            "name": "Squatter",
            "username": "",
            "credential": {
                "id": encode_cred_id(&auth.cred_id),
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "attestationObject": URL_SAFE_NO_PAD.encode(&attestation),
                    "transports": ["internal"],
                }
            }
        }),
    )
    .await;
    assert_eq!(complete.status, StatusCode::OK, "{}", complete.text());
    let attacker_cookie = complete
        .set_cookie()
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("__Host-noite_id_session=")
        .unwrap()
        .to_string();
    let user_id = complete.json()["user"]["id"].as_str().unwrap().to_string();
    assert_eq!(
        store::list_passkeys(&h.state.pool, &user_id)
            .await
            .unwrap()
            .len(),
        1
    );
    let attacker_me = id_get(&h, "/identity/me", Some(&attacker_cookie)).await;
    assert_eq!(attacker_me.status, StatusCode::OK);

    // The squatter pre-approves an OIDC client and an edge project so those
    // consents would carry over to the real owner without the takeover.
    let now = crate::models::now_iso();
    sqlx::query(
        "INSERT INTO identity_client (id, name, public, open_to_all, created_at, updated_at) \
         VALUES ('squat-client', 'Squat App', 1, 1, ?, ?)",
    )
    .bind(&now)
    .bind(&now)
    .execute(&h.state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO identity_consent (client_id, user_id, scopes, granted_at) \
         VALUES ('squat-client', ?, '[\"openid\"]', ?)",
    )
    .bind(&user_id)
    .bind(&now)
    .execute(&h.state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO identity_edge_consent (user_id, project_id, host, granted_at) \
         VALUES (?, 'squat-project', 'squat.localhost', ?)",
    )
    .bind(&user_id)
    .bind(&now)
    .execute(&h.state.pool)
    .await
    .unwrap();

    // Alice proves the address with an email code. First verification claims
    // the account: the attacker's passkey, session and consents disappear.
    let code = store::issue_email_code(&h.state.pool, &user_id)
        .await
        .unwrap();
    let login = id_post_json(
        &h,
        "/identity/email/complete",
        None,
        json!({ "email": "alice@corp.example", "code": code }),
    )
    .await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.text());
    assert_eq!(login.json()["user"]["email_verified"], true);
    assert!(
        store::list_passkeys(&h.state.pool, &user_id)
            .await
            .unwrap()
            .is_empty(),
        "takeover must remove the squatter passkey"
    );
    let oidc_consents: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM identity_consent WHERE user_id = ?")
            .bind(&user_id)
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
    assert_eq!(oidc_consents.0, 0, "takeover must drop OIDC consents");
    let edge_consents: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM identity_edge_consent WHERE user_id = ?")
            .bind(&user_id)
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
    assert_eq!(edge_consents.0, 0, "takeover must drop edge consents");
    let attacker_me = id_get(&h, "/identity/me", Some(&attacker_cookie)).await;
    assert_eq!(attacker_me.status, StatusCode::UNAUTHORIZED);
    let alice_cookie = login
        .set_cookie()
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("__Host-noite_id_session=")
        .unwrap()
        .to_string();
    let alice_me = id_get(&h, "/identity/me", Some(&alice_cookie)).await;
    assert_eq!(alice_me.status, StatusCode::OK);
    h.finish().await;
}

#[tokio::test]
async fn operator_routes_allow_loopback_hosts_and_refuse_identity_host() {
    let h = Harness::new().await;
    for host in ["localhost:8080", "127.0.0.1:18080"] {
        let projects = req(&h, "GET", "/api/v1/projects", Some(host), &[], None).await;
        assert_eq!(
            projects.status,
            StatusCode::UNAUTHORIZED,
            "{host}: {}",
            projects.text()
        );
        let signin = req(&h, "GET", "/auth/signin", Some(host), &[], None).await;
        assert_eq!(
            signin.status,
            StatusCode::FOUND,
            "{host}: {}",
            signin.text()
        );
        let loc = signin.location();
        assert!(
            loc.starts_with("http://id.localhost:9080/operator/authorize?"),
            "{host}: {loc}"
        );
    }
    for path in ["/api/v1/projects", "/auth/signin"] {
        let res = req(&h, "GET", path, Some(ID_HOST), &[], None).await;
        assert_eq!(
            res.status,
            StatusCode::NOT_FOUND,
            "{path} on identity host: {}",
            res.text()
        );
    }
    h.finish().await;
}

#[tokio::test]
async fn logout_confirmation_form_posts_to_logout_route() {
    let h = Harness::new().await;
    let user_id = seed_user(&h, "formlogout@example.com", "Form Logout").await;
    let session = seed_session(&h, &user_id).await;
    let cookie_header = format!("{}={session}", store::SESSION_COOKIE);

    let page = id_get(&h, "/logout", Some(&session)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.text().contains("action=\"/logout\""),
        "{}",
        page.text()
    );

    let res = req(
        &h,
        "POST",
        "/logout",
        Some(ID_HOST),
        &[
            ("content-type", "application/x-www-form-urlencoded"),
            ("origin", ID_ORIGIN),
            ("cookie", &cookie_header),
        ],
        Some("confirm=1"),
    )
    .await;
    assert_eq!(res.status, StatusCode::FOUND, "{}", res.text());
    assert!(res.location().ends_with("/signin"), "{}", res.location());
    assert!(res.set_cookie().contains("Max-Age=0"));
    let me = id_get(&h, "/identity/me", Some(&session)).await;
    assert_eq!(me.status, StatusCode::UNAUTHORIZED);
    h.finish().await;
}

#[tokio::test]
async fn consent_pages_carry_redirect_origin_in_form_action_csp() {
    let h = Harness::new().await;
    let user_id = seed_user(&h, "csp@example.com", "CSP User").await;
    let session = seed_session(&h, &user_id).await;
    let (client_id, _) = create_test_client(
        &h,
        "CSP App",
        true,
        vec!["https://app.example/cb"],
        vec![],
        true,
    )
    .await;

    // OIDC consent page includes the client redirect origin.
    let q = authorize_query(&client_id, "https://app.example/cb", "openid", &[]);
    let consent = id_get(&h, &format!("/authorize?{q}"), Some(&session)).await;
    assert_eq!(consent.status, StatusCode::OK);
    let csp = consent.header("content-security-policy");
    assert!(
        csp.contains("form-action 'self' https://app.example"),
        "{csp}"
    );

    // Edge consent page includes the project return_to origin.
    let app = h.seed_app("cspapp").await;
    let return_to = "http://cspapp.localhost:9080/after";
    let path = format!(
        "/edge/authorize?project={}&return_to={}&state=s",
        app.id,
        urlencode(return_to)
    );
    let edge = id_get(&h, &path, Some(&session)).await;
    assert_eq!(edge.status, StatusCode::OK);
    let csp = edge.header("content-security-policy");
    assert!(
        csp.contains("form-action 'self' http://cspapp.localhost:9080"),
        "{csp}"
    );

    // end_session confirmation page includes the registered post-logout origin.
    seed_admin(&h).await;
    let (status, client) = admin_post(
        &h,
        "/identity/clients",
        json!({
            "name": "CSP Logout App",
            "public": true,
            "redirectUris": ["https://app.example/cb"],
            "postLogoutRedirectUris": ["https://logout.example/done"],
            "allowedGroups": [],
            "openToAll": true,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{client}");
    let logout_client = client["id"].as_str().unwrap().to_string();
    let confirm = id_get(
        &h,
        &format!(
            "/end_session?client_id={logout_client}&post_logout_redirect_uri={}&state=s",
            urlencode("https://logout.example/done")
        ),
        Some(&session),
    )
    .await;
    assert_eq!(confirm.status, StatusCode::OK, "{}", confirm.text());
    let csp = confirm.header("content-security-policy");
    assert!(
        csp.contains("form-action 'self' https://logout.example"),
        "{csp}"
    );
    h.finish().await;
}

#[tokio::test]
async fn open_signup_verification_mail_shares_per_target_budget() {
    // Enabled configuration; port 1 is never dialled because no user exists
    // for the request spurts and the signup verification send is limited.
    let h = smtp_harness(1).await;
    seed_admin(&h).await;
    let (status, _) = h
        .rest(
            "PUT",
            "/api/v1/identity/settings/signup",
            Some(json!({ "open": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // Exhaust the shared per-target budget (3 / 15 min) for the address.
    for _ in 0..3 {
        let res = id_post_json_as(
            &h,
            "/identity/email/request",
            None,
            "203.0.113.50",
            json!({ "email": "limited-signup@example.com" }),
        )
        .await;
        assert_eq!(res.status, StatusCode::OK, "{}", res.text());
    }

    let opts = id_post_json(
        &h,
        "/identity/register/options",
        None,
        json!({ "email": "limited-signup@example.com", "name": "Limited" }),
    )
    .await;
    assert_eq!(opts.status, StatusCode::OK, "{}", opts.text());
    let opts = opts.json();
    let challenge_id = opts["challenge_id"].as_str().unwrap().to_string();
    let challenge = URL_SAFE_NO_PAD
        .decode(opts["publicKey"]["challenge"].as_str().unwrap())
        .unwrap();
    let auth = SoftAuth::p256();
    let (client_data, attestation) = auth.register("id.localhost", ID_ORIGIN, &challenge, None);
    let complete = id_post_json(
        &h,
        "/identity/register/complete",
        None,
        json!({
            "challenge_id": challenge_id,
            "email": "limited-signup@example.com",
            "name": "Limited",
            "username": "",
            "credential": {
                "id": encode_cred_id(&auth.cred_id),
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "attestationObject": URL_SAFE_NO_PAD.encode(&attestation),
                    "transports": ["internal"],
                }
            }
        }),
    )
    .await;
    assert_eq!(complete.status, StatusCode::OK, "{}", complete.text());
    assert_eq!(complete.json()["email_verification_sent"], false);
    h.finish().await;
}

#[tokio::test]
async fn email_login_on_already_verified_account_keeps_consents() {
    let h = Harness::new().await;
    let user_id = seed_user(&h, "verified@example.com", "Verified User").await;
    let now = crate::models::now_iso();
    sqlx::query(
        "INSERT INTO identity_client (id, name, public, open_to_all, created_at, updated_at) \
         VALUES ('keep-client', 'Keep App', 1, 1, ?, ?)",
    )
    .bind(&now)
    .bind(&now)
    .execute(&h.state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO identity_consent (client_id, user_id, scopes, granted_at) \
         VALUES ('keep-client', ?, '[\"openid\"]', ?)",
    )
    .bind(&user_id)
    .bind(&now)
    .execute(&h.state.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO identity_edge_consent (user_id, project_id, host, granted_at) \
         VALUES (?, 'keep-project', 'keep.localhost', ?)",
    )
    .bind(&user_id)
    .bind(&now)
    .execute(&h.state.pool)
    .await
    .unwrap();
    let code = store::issue_email_code(&h.state.pool, &user_id)
        .await
        .unwrap();
    let login = id_post_json(
        &h,
        "/identity/email/complete",
        None,
        json!({ "email": "verified@example.com", "code": code }),
    )
    .await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.text());
    let oidc_consents: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM identity_consent WHERE user_id = ?")
            .bind(&user_id)
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
    assert_eq!(oidc_consents.0, 1);
    let edge_consents: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM identity_edge_consent WHERE user_id = ?")
            .bind(&user_id)
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
    assert_eq!(edge_consents.0, 1);
    h.finish().await;
}

#[tokio::test]
async fn claim_requires_verified_invitation_email_or_no_email() {
    let h = Harness::new().await;
    let invited = crate::authority::admin::exec_admin_for_test(
        &h.state.pool,
        &[
            "invite",
            "--scope",
            "project:read",
            "--instance",
            "--email",
            "unverified@example.com",
        ],
        Some(API_ORIGIN),
    )
    .await
    .unwrap();
    let token = invited["invite_url"]
        .as_str()
        .unwrap()
        .rsplit('#')
        .next()
        .unwrap()
        .to_string();
    let user = store::create_user(
        &h.state.pool,
        "unverified@example.com",
        false,
        "",
        "Unverified",
    )
    .await
    .unwrap();
    let mut conn = h.state.pool.acquire().await.unwrap();
    let (_, session) = store::create_session(&mut conn, &user.id, store::AUTH_PASSKEY)
        .await
        .unwrap();
    drop(conn);
    let refused = id_post_json(
        &h,
        "/identity/operator/claim",
        Some(&session),
        json!({"token": token}),
    )
    .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{}",
        refused.text()
    );
    // The failed claim rolled back: after verification the same token works.
    sqlx::query("UPDATE identity_user SET email_verified = 1 WHERE id = ?")
        .bind(&user.id)
        .execute(&h.state.pool)
        .await
        .unwrap();
    let claimed = id_post_json(
        &h,
        "/identity/operator/claim",
        Some(&session),
        json!({"token": token}),
    )
    .await;
    assert_eq!(claimed.status, StatusCode::OK, "{}", claimed.text());
    let linked = crate::authority::operator::principal_for_identity(&h.state.pool, &user.id)
        .await
        .unwrap();
    assert!(linked.is_some());

    // An invitation with no email is claimable by an unverified account.
    let no_email_invite = crate::authority::admin::exec_admin_for_test(
        &h.state.pool,
        &["invite", "--scope", "project:read", "--instance"],
        Some(API_ORIGIN),
    )
    .await
    .unwrap();
    let token2 = no_email_invite["invite_url"]
        .as_str()
        .unwrap()
        .rsplit('#')
        .next()
        .unwrap()
        .to_string();
    let user2 = store::create_user(&h.state.pool, "", false, "", "No Email")
        .await
        .unwrap();
    let mut conn = h.state.pool.acquire().await.unwrap();
    let (_, session2) = store::create_session(&mut conn, &user2.id, store::AUTH_PASSKEY)
        .await
        .unwrap();
    drop(conn);
    let claimed2 = id_post_json(
        &h,
        "/identity/operator/claim",
        Some(&session2),
        json!({"token": token2}),
    )
    .await;
    assert_eq!(claimed2.status, StatusCode::OK, "{}", claimed2.text());
    h.finish().await;
}

#[tokio::test]
async fn email_code_session_requires_passkey_stepup_for_operator_handoff() {
    let h = Harness::new().await;
    let principal_id = "op-stepup";
    crate::authority::create_principal(&h.state.pool, principal_id, "operator", "Stepup")
        .await
        .unwrap();
    let user_id = seed_user(&h, "stepup@example.com", "Stepup").await;
    let mut conn = h.state.pool.acquire().await.unwrap();
    crate::authority::operator::link_identity(&mut conn, principal_id, &user_id)
        .await
        .unwrap();
    let (_, email_session) = store::create_session(&mut conn, &user_id, store::AUTH_EMAIL_CODE)
        .await
        .unwrap();
    drop(conn);
    let loaded = store::load_session(&h.state.pool, &email_session)
        .await
        .unwrap()
        .expect("email session");
    assert_eq!(loaded.auth_method, store::AUTH_EMAIL_CODE);
    let return_to = format!("{API_ORIGIN}/auth/account");
    let handoff_state = signed_handoff_state(&h, &return_to, None);
    let authorize_path = format!(
        "/operator/authorize?return_to={}&state={}",
        urlencode(&return_to),
        urlencode(&handoff_state)
    );
    let stepped = id_get(&h, &authorize_path, Some(&email_session)).await;
    assert_eq!(stepped.status, StatusCode::OK, "{}", stepped.text());
    assert!(
        stepped.text().contains("Verify with passkey"),
        "{}",
        stepped.text()
    );
    assert!(stepped.headers.get("location").is_none());

    // A linked email-code session cannot enroll, verify, or remove passkeys.
    let mut conn = h.state.pool.acquire().await.unwrap();
    store::register_passkey(
        &mut conn,
        &user_id,
        "linked-credential",
        -7,
        b"cose-key",
        0,
        "internal",
        "",
        "linked",
    )
    .await
    .unwrap();
    drop(conn);
    let options = id_post_json(
        &h,
        "/identity/passkeys/options",
        Some(&email_session),
        json!({}),
    )
    .await;
    assert_eq!(options.status, StatusCode::FORBIDDEN, "{}", options.text());
    assert_eq!(options.json()["error"], "passkey_required");
    let complete = id_post_json(
        &h,
        "/identity/passkeys/complete",
        Some(&email_session),
        json!({}),
    )
    .await;
    assert_eq!(
        complete.status,
        StatusCode::FORBIDDEN,
        "{}",
        complete.text()
    );
    assert_eq!(complete.json()["error"], "passkey_required");
    let id_cookie = format!("{}={}", store::SESSION_COOKIE, email_session);
    let delete = req(
        &h,
        "DELETE",
        "/identity/passkeys/linked-credential",
        Some(ID_HOST),
        &[("origin", ID_ORIGIN), ("cookie", &id_cookie)],
        None,
    )
    .await;
    assert_eq!(delete.status, StatusCode::FORBIDDEN, "{}", delete.text());
    assert_eq!(delete.json()["error"], "passkey_required");
    assert_eq!(
        store::list_passkeys(&h.state.pool, &user_id)
            .await
            .unwrap()
            .len(),
        1
    );

    // Unlinked email-code accounts keep the existing passkey behavior.
    let unlinked_user = seed_user(&h, "unlinked-email@example.com", "Unlinked").await;
    let mut conn = h.state.pool.acquire().await.unwrap();
    let (_, unlinked_email_session) =
        store::create_session(&mut conn, &unlinked_user, store::AUTH_EMAIL_CODE)
            .await
            .unwrap();
    drop(conn);
    let unlinked_options = id_post_json(
        &h,
        "/identity/passkeys/options",
        Some(&unlinked_email_session),
        json!({}),
    )
    .await;
    assert_eq!(
        unlinked_options.status,
        StatusCode::OK,
        "{}",
        unlinked_options.text()
    );

    let passkey_session = seed_session(&h, &user_id).await;
    let redirected = id_get(&h, &authorize_path, Some(&passkey_session)).await;
    assert_eq!(
        redirected.status,
        StatusCode::FOUND,
        "{}",
        redirected.text()
    );
    assert!(redirected
        .location()
        .starts_with(&format!("{API_ORIGIN}/auth/callback?")));
    h.finish().await;
}

async fn seed_linked_access(
    h: &Harness,
    email: &str,
) -> (
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
) {
    let principal = format!("op-{}", crate::models::new_id());
    crate::authority::create_principal(&h.state.pool, &principal, "operator", "Linked")
        .await
        .unwrap();
    let user = store::create_user(&h.state.pool, email, true, "", "Linked")
        .await
        .unwrap();
    let mut conn = h.state.pool.acquire().await.unwrap();
    crate::authority::operator::link_identity(&mut conn, &principal, &user.id)
        .await
        .unwrap();
    drop(conn);
    let (_, session) = crate::authority::create_session(
        &h.state.pool,
        &principal,
        chrono::Utc::now().timestamp_millis(),
    )
        .await
        .unwrap();
    let (oauth, _) = crate::authority::create_grant_with_origin(
        &h.state.pool,
        &crate::authority::NewGrant {
            principal_id: principal.clone(),
            label: "oauth test".to_string(),
            scopes: vec![crate::authority::Scope::ProjectRead],
            resource: crate::authority::Resource::Instance,
            expires_at: None,
        },
        "oauth",
    )
    .await
    .unwrap();
    let (cli, _) = crate::authority::create_grant_with_origin(
        &h.state.pool,
        &crate::authority::NewGrant {
            principal_id: principal.clone(),
            label: "void cli login".to_string(),
            scopes: vec![crate::authority::Scope::InstanceAdmin],
            resource: crate::authority::Resource::Instance,
            expires_at: None,
        },
        "cli_login",
    )
    .await
    .unwrap();
    let (project_token, _) = crate::authority::create_grant_with_origin(
        &h.state.pool,
        &crate::authority::NewGrant {
            principal_id: principal.clone(),
            label: "my project token".to_string(),
            scopes: vec![crate::authority::Scope::ProjectRead],
            resource: crate::authority::Resource::Instance,
            expires_at: None,
        },
        "project_token",
    )
    .await
    .unwrap();
    let (manual, manual_bearer) = crate::authority::create_grant(
        &h.state.pool,
        &crate::authority::NewGrant {
            principal_id: principal.clone(),
            label: "oauth manual".to_string(),
            scopes: vec![crate::authority::Scope::ProjectRead],
            resource: crate::authority::Resource::Instance,
            expires_at: None,
        },
    )
    .await
    .unwrap();
    let family = format!("rf_{}", crate::models::new_id().replace('-', ""));
    sqlx::query(
        "INSERT INTO oauth_refresh_family (family_id, client_id, principal_id, created_at) VALUES (?, 'client', ?, ?)",
    )
    .bind(&family)
    .bind(&principal)
    .bind(crate::models::now_iso())
    .execute(&h.state.pool)
    .await
    .unwrap();
    (
        principal,
        user.id,
        session,
        oauth.id,
        cli.id,
        manual.id,
        family,
        manual_bearer,
        project_token.id,
    )
}

async fn grant_revoked(h: &Harness, id: &str) -> bool {
    let value: Option<String> = sqlx::query_scalar("SELECT revoked_at FROM grant WHERE id = ?")
        .bind(id)
        .fetch_one(&h.state.pool)
        .await
        .unwrap();
    value.is_some()
}

#[tokio::test]
async fn identity_disable_delete_unlink_and_disable_guard_operator_access() {
    let h = Harness::new().await;
    // Disable revokes sessions, OAuth/CLI grants and refresh families, but
    // leaves a manual bearer untouched.
    let (principal, user, session, oauth, cli, manual, family, manual_bearer, project_token) =
        seed_linked_access(&h, "disable@example.com").await;
    assert!(crate::authority::load_session(&h.state.pool, &session)
        .await
        .unwrap()
        .is_some());
    assert!(store::disable_user(&h.state.pool, &user).await.unwrap());
    assert!(crate::authority::load_session(&h.state.pool, &session)
        .await
        .unwrap()
        .is_none());
    let open_sessions: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM auth_session WHERE principal_id = ? AND revoked_at IS NULL",
    )
    .bind(&principal)
    .fetch_one(&h.state.pool)
    .await
    .unwrap();
    assert_eq!(open_sessions.0, 0);
    assert!(grant_revoked(&h, &oauth).await);
    assert!(grant_revoked(&h, &cli).await);
    assert!(grant_revoked(&h, &project_token).await);
    assert!(!grant_revoked(&h, &manual).await);
    let family_revoked: Option<String> =
        sqlx::query_scalar("SELECT revoked_at FROM oauth_refresh_family WHERE family_id = ?")
            .bind(&family)
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
    assert!(family_revoked.is_some());
    assert!(
        crate::authority::authenticate(&h.state.pool, &manual_bearer)
            .await
            .unwrap()
            .is_some()
    );

    // Delete revokes the same linked access and removes the link.
    let (principal2, user2, session2, oauth2, cli2, _manual2, family2, _bearer2, project_token2) =
        seed_linked_access(&h, "delete@example.com").await;
    assert!(store::delete_user(&h.state.pool, &user2).await.unwrap());
    assert!(crate::authority::load_session(&h.state.pool, &session2)
        .await
        .unwrap()
        .is_none());
    assert!(grant_revoked(&h, &oauth2).await);
    assert!(grant_revoked(&h, &cli2).await);
    assert!(grant_revoked(&h, &project_token2).await);
    let family2_revoked: Option<String> =
        sqlx::query_scalar("SELECT revoked_at FROM oauth_refresh_family WHERE family_id = ?")
            .bind(&family2)
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
    assert!(family2_revoked.is_some());
    let links: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM principal_identity WHERE principal_id = ?")
            .bind(&principal2)
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
    assert_eq!(links.0, 0);

    // Removing the link or disabling the identity user alone refuses the
    // session on every subsequent load.
    let (principal3, _user3, session3, _oauth3, _cli3, _manual3, _family3, _bearer3, _project3) =
        seed_linked_access(&h, "unlink@example.com").await;
    sqlx::query("DELETE FROM principal_identity WHERE principal_id = ?")
        .bind(&principal3)
        .execute(&h.state.pool)
        .await
        .unwrap();
    assert!(crate::authority::load_session(&h.state.pool, &session3)
        .await
        .unwrap()
        .is_none());

    let (_principal4, user4, session4, _oauth4, _cli4, _manual4, _family4, _bearer4, _project4) =
        seed_linked_access(&h, "guarded@example.com").await;
    sqlx::query("UPDATE identity_user SET disabled_at = ? WHERE id = ?")
        .bind(crate::models::now_iso())
        .bind(&user4)
        .execute(&h.state.pool)
        .await
        .unwrap();
    assert!(crate::authority::load_session(&h.state.pool, &session4)
        .await
        .unwrap()
        .is_none());
    h.finish().await;
}

#[tokio::test]
async fn admin_link_binds_existing_principals_to_new_or_existing_noite_id_users() {
    let h = Harness::new().await;
    let principal = "existing-admin";
    crate::authority::create_principal(&h.state.pool, principal, "operator", "Existing")
        .await
        .unwrap();
    crate::authority::create_entitlement(
        &h.state.pool,
        &crate::authority::NewEntitlement {
            principal_id: principal.to_string(),
            label: "standing".to_string(),
            scopes: vec![crate::authority::Scope::InstanceAdmin],
            resource: crate::authority::Resource::Instance,
        },
    )
    .await
    .unwrap();
    let (manual, manual_bearer) = crate::authority::create_grant(
        &h.state.pool,
        &crate::authority::NewGrant {
            principal_id: principal.to_string(),
            label: "manual".to_string(),
            scopes: vec![crate::authority::Scope::ProjectRead],
            resource: crate::authority::Resource::Instance,
            expires_at: None,
        },
    )
    .await
    .unwrap();
    let linked = crate::authority::admin::exec_admin_for_test(
        &h.state.pool,
        &["link", "--principal", principal],
        Some(API_ORIGIN),
    )
    .await
    .expect("admin link");
    assert_eq!(linked["principal_id"], principal);
    let link_expires =
        chrono::DateTime::parse_from_rfc3339(linked["expires_at"].as_str().expect("expires_at"))
            .expect("rfc3339")
            .with_timezone(&chrono::Utc);
    let link_ttl = (link_expires - chrono::Utc::now()).num_seconds();
    assert!(
        (25 * 60..=31 * 60).contains(&link_ttl),
        "admin link invite should expire in ~30 min, got {link_ttl}s"
    );
    let invite_url = linked["invite_url"].as_str().unwrap();
    assert!(invite_url.starts_with(&format!("{ID_ORIGIN}/signup#nio_")));
    let token = invite_url.rsplit('#').next().unwrap().to_string();
    let auth = SoftAuth::p256();
    let (complete, user_id) =
        register_operator_invitee(&h, &token, &auth, "", "Linked Existing").await;
    assert_eq!(complete.status, StatusCode::OK, "{}", complete.text());
    let linked_now = crate::authority::operator::principal_for_identity(&h.state.pool, &user_id)
        .await
        .unwrap();
    assert_eq!(linked_now.as_deref(), Some(principal));
    assert!(!grant_revoked(&h, &manual.id).await);
    assert!(
        crate::authority::authenticate(&h.state.pool, &manual_bearer)
            .await
            .unwrap()
            .is_some()
    );
    let standing = crate::authority::grants::entitlements_for_principal(&h.state.pool, principal)
        .await
        .unwrap();
    assert_eq!(standing.len(), 1);

    // Existing signed-in Noite ID user claims a link for another principal.
    let principal2 = "existing-claimer";
    crate::authority::create_principal(&h.state.pool, principal2, "operator", "Claimer")
        .await
        .unwrap();
    let linked2 = crate::authority::admin::exec_admin_for_test(
        &h.state.pool,
        &["link", "--principal", principal2],
        Some(API_ORIGIN),
    )
    .await
    .expect("second admin link");
    let token2 = linked2["invite_url"]
        .as_str()
        .unwrap()
        .rsplit('#')
        .next()
        .unwrap()
        .to_string();
    // A second admin link for the same principal must be consumed when one
    // is claimed, so it cannot revive the link after user deletion.
    let duplicate_link = crate::authority::admin::exec_admin_for_test(
        &h.state.pool,
        &["link", "--principal", principal2],
        Some(API_ORIGIN),
    )
    .await
    .expect("duplicate admin link");
    let duplicate_token = duplicate_link["invite_url"]
        .as_str()
        .unwrap()
        .rsplit('#')
        .next()
        .unwrap()
        .to_string();
    let existing_user = seed_user(&h, "existing-claimer@example.com", "Claimer").await;
    let existing_session = seed_session(&h, &existing_user).await;
    let claimed = id_post_json(
        &h,
        "/identity/operator/claim",
        Some(&existing_session),
        json!({"token": token2}),
    )
    .await;
    assert_eq!(claimed.status, StatusCode::OK, "{}", claimed.text());
    let linked_claim =
        crate::authority::operator::principal_for_identity(&h.state.pool, &existing_user)
            .await
            .unwrap();
    assert_eq!(linked_claim.as_deref(), Some(principal2));
    assert!(store::delete_user(&h.state.pool, &existing_user)
        .await
        .unwrap());
    let fresh_user = seed_user(&h, "stale-link@example.com", "Stale Link").await;
    let fresh_session = seed_session(&h, &fresh_user).await;
    let stale = id_post_json(
        &h,
        "/identity/operator/claim",
        Some(&fresh_session),
        json!({"token": duplicate_token}),
    )
    .await;
    assert_eq!(
        stale.status,
        StatusCode::BAD_REQUEST,
        "other link invitations must be consumed: {}",
        stale.text()
    );

    // Linking an already-linked principal is refused.
    let again = crate::authority::admin::exec_admin_for_test(
        &h.state.pool,
        &["link", "--principal", principal],
        Some(API_ORIGIN),
    )
    .await;
    assert!(again.is_err());
    h.finish().await;
}

#[tokio::test]
async fn auth_pages_are_rate_limited_and_handoff_flood_does_not_block_fresh_browser() {
    for path in [
        "/auth/signin",
        "/auth/account",
        "/auth/callback?code=x&state=y",
    ] {
        let h = Harness::with_config(|cfg| cfg.auth_rate_per_min = 1).await;
        let first = req(&h, "GET", path, Some(API_HOST), &[], None).await;
        assert_ne!(
            first.status,
            StatusCode::TOO_MANY_REQUESTS,
            "{path}: {}",
            first.text()
        );
        let second = req(&h, "GET", path, Some(API_HOST), &[], None).await;
        assert_eq!(
            second.status,
            StatusCode::TOO_MANY_REQUESTS,
            "{path} was not rate limited"
        );
        h.finish().await;
    }

    let h = Harness::with_config(|cfg| cfg.auth_rate_per_min = 1_000_000).await;
    // A flood of pending hand-offs from one client must not consume a
    // global budget that refuses a fresh browser.
    for _ in 0..10_005 {
        let resp = req(
            &h,
            "GET",
            "/auth/signin",
            Some(API_HOST),
            &[("x-noite-client-ip", "198.51.100.7")],
            None,
        )
        .await;
        assert_eq!(resp.status, StatusCode::FOUND, "{}", resp.text());
    }
    let fresh = req(
        &h,
        "GET",
        "/auth/signin",
        Some(API_HOST),
        &[("x-noite-client-ip", "203.0.113.9")],
        None,
    )
    .await;
    assert_eq!(fresh.status, StatusCode::FOUND, "{}", fresh.text());
    h.finish().await;
}

#[tokio::test]
async fn custom_scheme_redirect_adds_scheme_form_action_source() {
    let h = Harness::new().await;
    let user_id = seed_user(&h, "native@example.com", "Native User").await;
    let session = seed_session(&h, &user_id).await;
    let (client_id, _) =
        create_test_client(&h, "Native App", true, vec!["myapp://cb"], vec![], true).await;
    let q = authorize_query(&client_id, "myapp://cb", "openid", &[]);
    let consent = id_get(&h, &format!("/authorize?{q}"), Some(&session)).await;
    assert_eq!(consent.status, StatusCode::OK, "{}", consent.text());
    assert!(
        consent.text().contains("Authorize Native App"),
        "{}",
        consent.text()
    );
    let csp = consent.header("content-security-policy");
    assert!(
        csp.contains("form-action 'self' myapp:"),
        "custom scheme missing from CSP: {csp}"
    );

    // Helper-level coverage of the origin shapes and dangerous-scheme refusal.
    assert_eq!(
        super::validated_form_origin("myapp://cb").as_deref(),
        Some("myapp:")
    );
    assert_eq!(
        super::validated_form_origin("https://app.example/cb?x=1").as_deref(),
        Some("https://app.example")
    );
    assert_eq!(
        super::validated_form_origin("http://127.0.0.1:19100/cb").as_deref(),
        Some("http://127.0.0.1:19100")
    );
    for bad in [
        "javascript:alert(1)",
        "data:text/html,x",
        "file:///etc/passwd",
        "blob:https://app.example/id",
        "https://user@app.example/cb",
    ] {
        assert_eq!(super::validated_form_origin(bad), None, "{bad}");
    }
    h.finish().await;
}

// ---------------------------------------------------------------------------
// Operator sign-in hand-off, bootstrap, invitations and recovery
// ---------------------------------------------------------------------------

const API_HOST: &str = "api.localhost:9080";
const API_ORIGIN: &str = "http://api.localhost:9080";
const OPERATOR_COOKIE: &str = "__Host-noite_session";

fn set_cookie_token(resp: &Resp, name: &str) -> String {
    resp.header("set-cookie")
        .split(';')
        .next()
        .unwrap_or_default()
        .strip_prefix(&format!("{name}="))
        .unwrap_or_default()
        .to_string()
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    parsed
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.to_string())
}

async fn api_get(h: &Harness, path: &str, cookie: Option<&str>) -> Resp {
    let cookie_header = cookie.map(|c| format!("{OPERATOR_COOKIE}={c}"));
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(c) = cookie_header.as_deref() {
        headers.push(("cookie", c));
    }
    req(h, "GET", path, Some(API_HOST), &headers, None).await
}

async fn api_post_form(h: &Harness, path: &str, cookie: Option<&str>, form: &str) -> Resp {
    let cookie_header = cookie.map(|c| format!("{OPERATOR_COOKIE}={c}"));
    let mut headers: Vec<(&str, &str)> = vec![
        ("content-type", "application/x-www-form-urlencoded"),
        ("origin", API_ORIGIN),
    ];
    if let Some(c) = cookie_header.as_deref() {
        headers.push(("cookie", c));
    }
    req(h, "POST", path, Some(API_HOST), &headers, Some(form)).await
}

async fn pending_handoff(h: &Harness, next: Option<&str>) -> (String, String) {
    let path = match next {
        Some(next) => format!("/auth/signin?next={}", urlencode(next)),
        None => "/auth/signin".to_string(),
    };
    let resp = req(h, "GET", &path, Some(API_HOST), &[], None).await;
    assert_eq!(resp.status, StatusCode::FOUND, "{}", resp.text());
    let state = query_param(&resp.location(), "state").expect("state in authorize redirect");
    let pair = resp
        .set_cookie()
        .split(';')
        .next()
        .unwrap_or_default()
        .to_string();
    assert!(
        pair.starts_with(crate::authority::operator::HANDOFF_COOKIE_PREFIX),
        "handoff nonce cookie missing: {pair}"
    );
    (state, pair)
}

async fn callback_get(h: &Harness, code: &str, state: &str, cookie: Option<&str>) -> Resp {
    let path = format!(
        "/auth/callback?code={}&state={}",
        urlencode(code),
        urlencode(state)
    );
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(cookie) = cookie {
        headers.push(("cookie", cookie));
    }
    req(h, "GET", &path, Some(API_HOST), &headers, None).await
}

async fn register_operator_invitee(
    h: &Harness,
    token: &str,
    auth: &SoftAuth,
    email: &str,
    name: &str,
) -> (Resp, String) {
    let opts = id_post_json(
        h,
        "/identity/register/options",
        None,
        json!({"invite_token": token, "email": email, "name": name}),
    )
    .await;
    assert_eq!(opts.status, StatusCode::OK, "{}", opts.text());
    let opts = opts.json();
    let challenge_id = opts["challenge_id"]
        .as_str()
        .expect("challenge")
        .to_string();
    let challenge = URL_SAFE_NO_PAD
        .decode(opts["publicKey"]["challenge"].as_str().expect("challenge"))
        .expect("challenge bytes");
    let (client_data, attestation) = auth.register("id.localhost", ID_ORIGIN, &challenge, None);
    let complete = id_post_json(
        h,
        "/identity/register/complete",
        None,
        json!({
            "challenge_id": challenge_id,
            "invite_token": token,
            "email": email,
            "name": name,
            "username": "",
            "credential": {
                "id": encode_cred_id(&auth.cred_id),
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "attestationObject": URL_SAFE_NO_PAD.encode(&attestation),
                    "transports": ["internal"],
                }
            }
        }),
    )
    .await;
    let user_id = complete.json()["user"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    (complete, user_id)
}

/// Drive the real api `/auth/signin` → id `/operator/authorize` → api
/// `/auth/callback` redirects. Returns the final callback response.
async fn complete_operator_handoff(h: &Harness, id_cookie: &str, next: Option<&str>) -> Resp {
    let signin_path = match next {
        Some(next) => format!("/auth/signin?next={}", urlencode(next)),
        None => "/auth/signin".to_string(),
    };
    let first = req(h, "GET", &signin_path, Some(API_HOST), &[], None).await;
    assert_eq!(first.status, StatusCode::FOUND, "{}", first.text());
    let handoff_cookie = first
        .set_cookie()
        .split(';')
        .next()
        .unwrap_or_default()
        .to_string();
    assert!(
        handoff_cookie.starts_with(crate::authority::operator::HANDOFF_COOKIE_PREFIX),
        "handoff nonce missing"
    );
    let authorize_url = first.location();
    assert!(
        authorize_url.starts_with(&format!("{ID_ORIGIN}/operator/authorize?")),
        "{authorize_url}"
    );
    let return_to = query_param(&authorize_url, "return_to").expect("return_to");
    let state = query_param(&authorize_url, "state").expect("state");
    let authorize_path = format!(
        "/operator/authorize?return_to={}&state={}",
        urlencode(&return_to),
        urlencode(&state)
    );
    let authorized = id_get(h, &authorize_path, Some(id_cookie)).await;
    assert_eq!(
        authorized.status,
        StatusCode::FOUND,
        "{}",
        authorized.text()
    );
    let callback_url = authorized.location();
    assert!(
        callback_url.starts_with(&format!("{API_ORIGIN}/auth/callback?")),
        "{callback_url}"
    );
    let code = query_param(&callback_url, "code").expect("code");
    let callback_state = query_param(&callback_url, "state").expect("state");
    callback_get(h, &code, &callback_state, Some(&handoff_cookie)).await
}

async fn bootstrap_admin(
    h: &Harness,
    auth: &SoftAuth,
    email: &str,
    name: &str,
) -> (String, String, String, String) {
    let init = crate::authority::admin::exec_admin_for_test(
        &h.state.pool,
        &["init", "--display", name],
        Some(API_ORIGIN),
    )
    .await
    .expect("admin init");
    let principal_id = init["principal_id"]
        .as_str()
        .expect("principal")
        .to_string();
    let invite_url = init["invite_url"].as_str().expect("invite url");
    assert!(
        invite_url.starts_with(&format!("{ID_ORIGIN}/signup#nio_")),
        "{invite_url}"
    );
    let token = invite_url.rsplit('#').next().expect("token").to_string();
    let (complete, user_id) = register_operator_invitee(h, &token, auth, email, name).await;
    assert_eq!(complete.status, StatusCode::OK, "{}", complete.text());
    let id_cookie = set_cookie_token(&complete, store::SESSION_COOKIE);
    let landed = complete_operator_handoff(h, &id_cookie, None).await;
    assert_eq!(landed.status, StatusCode::FOUND, "{}", landed.text());
    assert_eq!(landed.location(), format!("{API_ORIGIN}/auth/account"));
    let operator_cookie = set_cookie_token(&landed, OPERATOR_COOKIE);
    assert!(!operator_cookie.is_empty());
    (principal_id, user_id, id_cookie, operator_cookie)
}

#[tokio::test]
async fn operator_handoff_is_single_use_expiring_origin_bound_and_state_checked() {
    let h = Harness::new().await;
    let principal_id = "op-handoff";
    crate::authority::create_principal(&h.state.pool, principal_id, "operator", "Handoff")
        .await
        .unwrap();
    let user_id = seed_user(&h, "handoff@example.com", "Handoff User").await;
    let mut conn = h.state.pool.acquire().await.unwrap();
    crate::authority::operator::link_identity(&mut conn, principal_id, &user_id)
        .await
        .unwrap();
    drop(conn);
    let session = seed_session(&h, &user_id).await;
    let return_to = format!("{API_ORIGIN}/auth/account");

    // Unlinked identity user is refused at the identity host.
    let other_user = seed_user(&h, "other@example.com", "Other").await;
    let other_session = seed_session(&h, &other_user).await;
    let unlinked = id_get(
        &h,
        &format!(
            "/operator/authorize?return_to={}&state={}",
            urlencode(&return_to),
            urlencode(&signed_handoff_state(&h, &return_to, None))
        ),
        Some(&other_session),
    )
    .await;
    assert_eq!(
        unlinked.status,
        StatusCode::FORBIDDEN,
        "{}",
        unlinked.text()
    );
    assert!(unlinked.text().contains("not linked"));

    // Without an identity session, authorize bounces to sign-in preserving
    // the full authorize request as `next`.
    let anon = id_get(
        &h,
        &format!(
            "/operator/authorize?return_to={}&state={}",
            urlencode(&return_to),
            urlencode(&signed_handoff_state(&h, &return_to, None))
        ),
        None,
    )
    .await;
    assert_eq!(anon.status, StatusCode::FOUND);
    assert!(anon
        .location()
        .starts_with(&format!("{ID_ORIGIN}/signin?next=")));

    // Mint a code via the real authorize endpoint for the same hand-off
    // state and browser nonce that will redeem it.
    let (handoff_state, handoff_cookie) = pending_handoff(&h, None).await;
    let authorized = id_get(
        &h,
        &format!(
            "/operator/authorize?return_to={}&state={}",
            urlencode(&return_to),
            urlencode(&handoff_state)
        ),
        Some(&session),
    )
    .await;
    assert_eq!(
        authorized.status,
        StatusCode::FOUND,
        "{}",
        authorized.text()
    );
    let callback = authorized.location();
    assert!(
        callback.starts_with(&format!("{API_ORIGIN}/auth/callback?")),
        "{callback}"
    );
    let code = query_param(&callback, "code").expect("code");

    // State mismatch is refused without consuming anything.
    let mismatch = callback_get(&h, &code, "wrong", Some(&handoff_cookie)).await;
    assert_eq!(mismatch.status, StatusCode::BAD_REQUEST);

    // Login CSRF: the nonce cookie must be present and match the state.
    let no_nonce = callback_get(&h, &code, &handoff_state, None).await;
    assert_eq!(no_nonce.status, StatusCode::BAD_REQUEST);
    let cookie_name = handoff_cookie.split('=').next().unwrap();
    let wrong_nonce = callback_get(
        &h,
        &code,
        &handoff_state,
        Some(&format!("{cookie_name}=wrong_nonce")),
    )
    .await;
    assert_eq!(wrong_nonce.status, StatusCode::BAD_REQUEST);

    // Correct state + browser nonce redeems the code, revokes any previous
    // session cookie presented, sets the operator cookie, lands on return_to,
    // and clears the handoff nonce cookie.
    let (_old_sid, old_operator_token) = crate::authority::create_session(
        &h.state.pool,
        principal_id,
        chrono::Utc::now().timestamp_millis(),
    )
            .await
            .unwrap();
    let combined = format!("{handoff_cookie}; {OPERATOR_COOKIE}={old_operator_token}");
    let landed = callback_get(&h, &code, &handoff_state, Some(&combined)).await;
    assert_eq!(landed.status, StatusCode::FOUND, "{}", landed.text());
    assert_eq!(landed.location(), return_to);
    let set_cookies: Vec<String> = landed
        .headers
        .get_all(axum::http::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();
    assert!(
        set_cookies.iter().any(|c| {
            c.starts_with(crate::authority::operator::HANDOFF_COOKIE_PREFIX)
                && c.contains("=;")
                && c.contains("Max-Age=0")
        }),
        "{set_cookies:?}"
    );
    let operator_token = set_cookie_token(&landed, OPERATOR_COOKIE);
    let info = crate::authority::load_session(&h.state.pool, &operator_token)
        .await
        .unwrap()
        .expect("operator session");
    assert_eq!(info.principal_id, principal_id);
    let old_revoked: Option<String> =
        sqlx::query_scalar("SELECT revoked_at FROM auth_session WHERE token_digest = ?")
            .bind(crate::authority::bearer_digest(&old_operator_token))
            .fetch_optional(&h.state.pool)
            .await
            .unwrap()
            .flatten();
    assert!(
        old_revoked.is_some(),
        "presented previous session was not revoked"
    );

    // Single use: the spent code fails even on its own state + nonce.
    let replay = callback_get(&h, &code, &handoff_state, Some(&handoff_cookie)).await;
    assert_eq!(replay.status, StatusCode::BAD_REQUEST);

    // Expiry.
    let (expiry_state, expiry_cookie) = pending_handoff(&h, None).await;
    let authorized = id_get(
        &h,
        &format!(
            "/operator/authorize?return_to={}&state={}",
            urlencode(&return_to),
            urlencode(&expiry_state)
        ),
        Some(&session),
    )
    .await;
    let expired_code = query_param(&authorized.location(), "code").expect("code");
    sqlx::query(
        "UPDATE identity_operator_code SET expires_at = '2000-01-01T00:00:00.000Z' WHERE consumed_at IS NULL",
    )
    .execute(&h.state.pool)
    .await
    .unwrap();
    let expired = callback_get(&h, &expired_code, &expiry_state, Some(&expiry_cookie)).await;
    assert_eq!(expired.status, StatusCode::BAD_REQUEST);

    // API-origin binding: a code minted for another origin is refused.
    let (wrong_origin_state, wrong_origin_cookie, wrong_origin_sid) =
        crate::authority::operator::create_handoff_state(
            h.state.config.require_master_key().expect("master key"),
            "signin",
            &return_to,
            None,
        )
        .unwrap();
    let wrong_origin = crate::authority::operator::mint_code(
        &h.state.pool,
        &user_id,
        "http://other-api.localhost:9080",
        &wrong_origin_sid,
        chrono::Utc::now().timestamp_millis(),
    )
    .await
    .unwrap()
    .expect("code");
    let wrong_origin_cookie = format!(
        "{}{}={}",
        crate::authority::operator::HANDOFF_COOKIE_PREFIX,
        wrong_origin_sid,
        wrong_origin_cookie
    );
    let refused = callback_get(
        &h,
        &wrong_origin,
        &wrong_origin_state,
        Some(&wrong_origin_cookie),
    )
    .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);

    // API-origin binding on the signed state as well: a state minted for
    // another API origin is refused even with a valid code and nonce.
    let wrong_state_origin = "http://other-api.localhost:9080/auth/account";
    let master = h.state.config.require_master_key().expect("master key");
    let (other_state, other_nonce, other_sid) = crate::authority::operator::create_handoff_state(
        master,
        "signin",
        wrong_state_origin,
        None,
    )
    .unwrap();
    let other_cookie = format!(
        "{}{}={}",
        crate::authority::operator::HANDOFF_COOKIE_PREFIX,
        other_sid,
        other_nonce
    );
    let good_code = crate::authority::operator::mint_code(
        &h.state.pool,
        &user_id,
        API_ORIGIN,
        &other_sid,
        chrono::Utc::now().timestamp_millis(),
    )
    .await
    .unwrap()
    .expect("code");
    let refused = callback_get(&h, &good_code, &other_state, Some(&other_cookie)).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);

    // Any other valid state is also refused: the code is bound to its
    // hand-off state digest, not merely to some signed state.
    let (different_state, different_cookie) = pending_handoff(&h, None).await;
    let (good_state, good_cookie) = pending_handoff(&h, None).await;
    let good_sid = good_cookie
        .split('=')
        .next()
        .unwrap()
        .strip_prefix(crate::authority::operator::HANDOFF_COOKIE_PREFIX)
        .unwrap()
        .to_string();
    let bound_code = crate::authority::operator::mint_code(
        &h.state.pool,
        &user_id,
        API_ORIGIN,
        &good_sid,
        chrono::Utc::now().timestamp_millis(),
    )
    .await
    .unwrap()
    .expect("code");
    let _ = good_state;
    let mismatched_state = callback_get(&h, &bound_code, &different_state, Some(&different_cookie))
        .await;
    assert_eq!(mismatched_state.status, StatusCode::BAD_REQUEST);
    let _ = good_cookie;

    // Disabled principal: authorize refuses, and a pre-minted code fails on
    // redeem.
    let (disabled_state, disabled_cookie) = pending_handoff(&h, None).await;
    let disabled_sid = disabled_cookie
        .split('=')
        .next()
        .unwrap()
        .strip_prefix(crate::authority::operator::HANDOFF_COOKIE_PREFIX)
        .unwrap()
        .to_string();
    let code_before_disable = crate::authority::operator::mint_code(
        &h.state.pool,
        &user_id,
        API_ORIGIN,
        &disabled_sid,
        chrono::Utc::now().timestamp_millis(),
    )
    .await
    .unwrap()
    .expect("code");
    sqlx::query("UPDATE principal SET disabled_at = ? WHERE id = ?")
        .bind(crate::models::now_iso())
        .bind(principal_id)
        .execute(&h.state.pool)
        .await
        .unwrap();
    let disabled = id_get(
        &h,
        &format!(
            "/operator/authorize?return_to={}&state={}",
            urlencode(&return_to),
            urlencode(&signed_handoff_state(&h, &return_to, None))
        ),
        Some(&session),
    )
    .await;
    assert_eq!(
        disabled.status,
        StatusCode::FORBIDDEN,
        "{}",
        disabled.text()
    );
    let refused = callback_get(
        &h,
        &code_before_disable,
        &disabled_state,
        Some(&disabled_cookie),
    )
    .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    h.finish().await;
}

#[tokio::test]
async fn operator_handoff_parallel_tabs_keep_separate_nonces() {
    let h = Harness::new().await;
    let principal_id = "op-parallel";
    crate::authority::create_principal(&h.state.pool, principal_id, "operator", "Parallel")
        .await
        .unwrap();
    let user_id = seed_user(&h, "parallel@example.com", "Parallel User").await;
    let mut conn = h.state.pool.acquire().await.unwrap();
    crate::authority::operator::link_identity(&mut conn, principal_id, &user_id)
        .await
        .unwrap();
    drop(conn);
    let session = seed_session(&h, &user_id).await;
    let return_to = format!("{API_ORIGIN}/auth/account");

    // Two tabs start independent handoffs; each gets its own nonce cookie.
    let (state1, cookie1) = pending_handoff(&h, None).await;
    let (state2, cookie2) = pending_handoff(&h, None).await;
    assert_ne!(
        cookie1.split('=').next(),
        cookie2.split('=').next(),
        "parallel tabs must not share a cookie name"
    );
    let authorized1 = id_get(
        &h,
        &format!(
            "/operator/authorize?return_to={}&state={}",
            urlencode(&return_to),
            urlencode(&state1)
        ),
        Some(&session),
    )
    .await;
    assert_eq!(authorized1.status, StatusCode::FOUND);
    let code1 = query_param(&authorized1.location(), "code").expect("code1");
    let landed1 = callback_get(&h, &code1, &state1, Some(&cookie1)).await;
    assert_eq!(landed1.status, StatusCode::FOUND, "{}", landed1.text());

    // Completing tab 1 must not break tab 2's nonce.
    let authorized2 = id_get(
        &h,
        &format!(
            "/operator/authorize?return_to={}&state={}",
            urlencode(&return_to),
            urlencode(&state2)
        ),
        Some(&session),
    )
    .await;
    assert_eq!(authorized2.status, StatusCode::FOUND);
    let code2 = query_param(&authorized2.location(), "code").expect("code2");
    let landed2 = callback_get(&h, &code2, &state2, Some(&cookie2)).await;
    assert_eq!(landed2.status, StatusCode::FOUND, "{}", landed2.text());
    h.finish().await;
}

#[tokio::test]
async fn bootstrap_link_creates_noite_id_user_and_signed_in_admin() {
    let h = Harness::new().await;
    let auth = SoftAuth::p256();
    let (principal_id, user_id, id_cookie, operator_cookie) =
        bootstrap_admin(&h, &auth, "founder@example.com", "Founder").await;
    assert_eq!(
        store::load_session(&h.state.pool, &id_cookie)
            .await
            .unwrap()
            .expect("passkey session")
            .auth_method,
        store::AUTH_PASSKEY
    );
    let linked: Option<(String,)> =
        sqlx::query_as("SELECT principal_id FROM principal_identity WHERE identity_user_id = ?")
            .bind(&user_id)
            .fetch_optional(&h.state.pool)
            .await
            .unwrap();
    assert_eq!(linked.unwrap().0, principal_id);
    let info = crate::authority::load_session(&h.state.pool, &operator_cookie)
        .await
        .unwrap()
        .expect("session");
    assert_eq!(info.principal_id, principal_id);
    let held = crate::authority::held_access(&h.state.pool, &principal_id)
        .await
        .unwrap();
    assert!(held
        .iter()
        .any(|a| a.allows(crate::authority::Scope::InstanceAdmin, None, None)));
    h.finish().await;
}

#[tokio::test]
async fn invite_links_new_or_existing_noite_id_user_to_principal_with_grants() {
    let h = Harness::new().await;
    let auth = SoftAuth::p256();
    // Admin CLI invite: new Noite ID user signs up and links.
    let invited = crate::authority::admin::exec_admin_for_test(
        &h.state.pool,
        &[
            "invite",
            "--scope",
            "project:read",
            "--scope",
            "project:preview",
            "--project",
            "p1",
            "--label",
            "reviewer",
            "--email",
            "reviewer@example.com",
        ],
        Some(API_ORIGIN),
    )
    .await
    .expect("admin invite");
    let principal_id = invited["principal_id"].as_str().unwrap().to_string();
    let invite_url = invited["invite_url"].as_str().unwrap();
    assert!(invite_url.starts_with(&format!("{ID_ORIGIN}/signup#nio_")));
    let token = invite_url.rsplit('#').next().unwrap().to_string();
    let (complete, user_id) =
        register_operator_invitee(&h, &token, &auth, "reviewer@example.com", "Reviewer").await;
    assert_eq!(complete.status, StatusCode::OK, "{}", complete.text());
    assert_eq!(
        complete.json()["continue_url"],
        json!(format!("{API_ORIGIN}/auth/signin?next=%2Fauth%2Faccount"))
    );
    let linked: Option<(String,)> =
        sqlx::query_as("SELECT principal_id FROM principal_identity WHERE identity_user_id = ?")
            .bind(&user_id)
            .fetch_optional(&h.state.pool)
            .await
            .unwrap();
    assert_eq!(linked.unwrap().0, principal_id);
    let standing =
        crate::authority::grants::entitlements_for_principal(&h.state.pool, &principal_id)
            .await
            .unwrap();
    assert_eq!(standing.len(), 1);
    assert_eq!(
        standing[0].scopes,
        vec![
            crate::authority::Scope::ProjectRead,
            crate::authority::Scope::ProjectPreview
        ]
    );
    assert_eq!(
        standing[0].resource,
        crate::authority::Resource::Project {
            project_id: "p1".to_string()
        }
    );
    // The invitation is single-use.
    let replay = id_post_json(
        &h,
        "/identity/register/options",
        None,
        json!({"invite_token": token}),
    )
    .await;
    assert_eq!(replay.status, StatusCode::BAD_REQUEST);

    // /api/v1/invites mints the same kind of Noite ID invitation, list and
    // revoke work, and an existing Noite ID user can claim it.
    seed_admin(&h).await;
    let (status, created) = h
        .rest(
            "POST",
            "/api/v1/invites",
            Some(json!({
                "scopes": ["project:read"],
                "resource": {"type": "instance"},
                "label": "api-invite",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let invite_id = created["id"].as_str().unwrap().to_string();
    let api_url = created["invite_url"].as_str().unwrap();
    assert!(
        api_url.starts_with(&format!("{ID_ORIGIN}/signup#nio_")),
        "{api_url}"
    );
    let api_token = api_url.rsplit('#').next().unwrap().to_string();
    let (status, listed) = h.rest("GET", "/api/v1/invites", None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let row = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == invite_id)
        .expect("listed invite");
    assert_eq!(row["label"], "api-invite");
    assert_eq!(row["scopes"], json!(["project:read"]));
    assert_eq!(row["resource"]["type"], "instance");

    let existing_user = seed_user(&h, "existing@example.com", "Existing").await;
    let existing_session = seed_session(&h, &existing_user).await;
    let claimed = id_post_json(
        &h,
        "/identity/operator/claim",
        Some(&existing_session),
        json!({"token": api_token}),
    )
    .await;
    assert_eq!(claimed.status, StatusCode::OK, "{}", claimed.text());
    assert_eq!(claimed.json()["linked"], true);
    let linked_principal =
        crate::authority::operator::principal_for_identity(&h.state.pool, &existing_user)
            .await
            .unwrap()
            .expect("linked");
    assert_eq!(claimed.json()["principal_id"], json!(linked_principal));

    // Revoke kills an unredeemed invitation.
    let (status, created2) = h
        .rest(
            "POST",
            "/api/v1/invites",
            Some(json!({
                "scopes": ["project:read"],
                "resource": {"type": "instance"},
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{created2}");
    let invite2 = created2["id"].as_str().unwrap().to_string();
    let token2 = created2["invite_url"]
        .as_str()
        .unwrap()
        .rsplit('#')
        .next()
        .unwrap()
        .to_string();
    let (status, _) = h
        .rest("DELETE", &format!("/api/v1/invites/{invite2}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, listed) = h.rest("GET", "/api/v1/invites", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(listed
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["id"] == invite2 && i["consumed_at"].is_string()));
    let dead = id_post_json(
        &h,
        "/identity/register/options",
        None,
        json!({"invite_token": token2}),
    )
    .await;
    assert_eq!(dead.status, StatusCode::BAD_REQUEST);
    h.finish().await;
}

#[tokio::test]
async fn recovery_adds_passkey_and_revokes_old_passkeys_and_sessions() {
    let h = Harness::new().await;
    let old_auth = SoftAuth::p256();
    let (principal_id, user_id, old_id_session, _operator_cookie) =
        bootstrap_admin(&h, &old_auth, "recover@example.com", "Recover").await;
    // An extra old operator session, as if another browser were signed in.
    let (_sid, old_operator_token) = crate::authority::create_session(
        &h.state.pool,
        &principal_id,
        chrono::Utc::now().timestamp_millis(),
    )
        .await
        .unwrap();
    assert!(
        crate::authority::load_session(&h.state.pool, &old_operator_token)
            .await
            .unwrap()
            .is_some()
    );
    let (oauth_grant, _oauth_bearer) = crate::authority::create_grant_with_origin(
        &h.state.pool,
        &crate::authority::NewGrant {
            principal_id: principal_id.clone(),
            label: "oauth test".to_string(),
            scopes: vec![crate::authority::Scope::ProjectRead],
            resource: crate::authority::Resource::Instance,
            expires_at: None,
        },
        "oauth",
    )
    .await
    .unwrap();
    let (cli_grant, _cli_bearer) = crate::authority::create_grant_with_origin(
        &h.state.pool,
        &crate::authority::NewGrant {
            principal_id: principal_id.clone(),
            label: "void cli login".to_string(),
            scopes: vec![crate::authority::Scope::InstanceAdmin],
            resource: crate::authority::Resource::Instance,
            expires_at: None,
        },
        "cli_login",
    )
    .await
    .unwrap();
    let (manual_grant, manual_bearer) = crate::authority::create_grant(
        &h.state.pool,
        &crate::authority::NewGrant {
            principal_id: principal_id.clone(),
            label: "manual".to_string(),
            scopes: vec![crate::authority::Scope::ProjectRead],
            resource: crate::authority::Resource::Instance,
            expires_at: None,
        },
    )
    .await
    .unwrap();
    let family_id = format!("rf_{}", crate::models::new_id().replace('-', ""));
    sqlx::query(
        "INSERT INTO oauth_refresh_family (family_id, client_id, principal_id, created_at) VALUES (?, 'client', ?, ?)",
    )
    .bind(&family_id)
    .bind(&principal_id)
    .bind(crate::models::now_iso())
    .execute(&h.state.pool)
    .await
    .unwrap();
    let old_passkeys = store::list_passkeys(&h.state.pool, &user_id).await.unwrap();
    assert_eq!(old_passkeys.len(), 1);

    let recovered = crate::authority::admin::exec_admin_for_test(
        &h.state.pool,
        &["recover", "--principal", &principal_id],
        Some(API_ORIGIN),
    )
    .await
    .expect("admin recover");
    let link = recovered["link_url"].as_str().unwrap();
    assert!(
        link.starts_with(&format!("{ID_ORIGIN}/recover#nor_")),
        "{link}"
    );
    let token = link.rsplit('#').next().unwrap().to_string();
    let recovered_again = crate::authority::admin::exec_admin_for_test(
        &h.state.pool,
        &["recover", "--principal", &principal_id],
        Some(API_ORIGIN),
    )
    .await
    .expect("second admin recover");
    let second_link = recovered_again["link_url"].as_str().unwrap();
    let second_token = second_link.rsplit('#').next().unwrap().to_string();

    let opts = id_post_json(
        &h,
        "/identity/recover/options",
        None,
        json!({"token": token}),
    )
    .await;
    assert_eq!(opts.status, StatusCode::OK, "{}", opts.text());
    let opts = opts.json();
    let challenge_id = opts["challenge_id"].as_str().unwrap().to_string();
    let challenge = URL_SAFE_NO_PAD
        .decode(opts["publicKey"]["challenge"].as_str().unwrap())
        .unwrap();
    let new_auth = SoftAuth::p256();
    let (client_data, attestation) = new_auth.register("id.localhost", ID_ORIGIN, &challenge, None);
    let complete = id_post_json(
        &h,
        "/identity/recover/complete",
        None,
        json!({
            "token": token,
            "challenge_id": challenge_id,
            "credential": {
                "id": encode_cred_id(&new_auth.cred_id),
                "type": "public-key",
                "response": {
                    "clientDataJSON": URL_SAFE_NO_PAD.encode(&client_data),
                    "attestationObject": URL_SAFE_NO_PAD.encode(&attestation),
                    "transports": ["internal"],
                }
            }
        }),
    )
    .await;
    assert_eq!(complete.status, StatusCode::OK, "{}", complete.text());
    assert!(complete.json()["continue_url"].as_str().is_some());
    let new_id_session = set_cookie_token(&complete, store::SESSION_COOKIE);
    assert!(!new_id_session.is_empty());
    // Old passkeys replaced by the new one; old sessions revoked.
    let now_passkeys = store::list_passkeys(&h.state.pool, &user_id).await.unwrap();
    assert_eq!(now_passkeys.len(), 1);
    assert_eq!(now_passkeys[0].cred_id, encode_cred_id(&new_auth.cred_id));
    assert!(store::load_session(&h.state.pool, &old_id_session)
        .await
        .unwrap()
        .is_none());
    assert!(store::load_session(&h.state.pool, &new_id_session)
        .await
        .unwrap()
        .is_some());
    assert!(
        crate::authority::load_session(&h.state.pool, &old_operator_token)
            .await
            .unwrap()
            .is_none()
    );
    let now_pass = store::load_session(&h.state.pool, &new_id_session)
        .await
        .unwrap()
        .expect("recovered session");
    assert_eq!(now_pass.auth_method, store::AUTH_PASSKEY);
    // OAuth access and refresh families plus CLI grants die on recovery.
    let oauth_revoked: Option<String> =
        sqlx::query_scalar("SELECT revoked_at FROM grant WHERE id = ?")
            .bind(&oauth_grant.id)
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
    assert!(oauth_revoked.is_some());
    let cli_revoked: Option<String> =
        sqlx::query_scalar("SELECT revoked_at FROM grant WHERE id = ?")
            .bind(&cli_grant.id)
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
    assert!(cli_revoked.is_some());
    let family_revoked: Option<String> =
        sqlx::query_scalar("SELECT revoked_at FROM oauth_refresh_family WHERE family_id = ?")
            .bind(&family_id)
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
    assert!(family_revoked.is_some());
    let manual_revoked: Option<String> =
        sqlx::query_scalar("SELECT revoked_at FROM grant WHERE id = ?")
            .bind(&manual_grant.id)
            .fetch_one(&h.state.pool)
            .await
            .unwrap();
    assert!(manual_revoked.is_none());
    assert!(
        crate::authority::authenticate(&h.state.pool, &manual_bearer)
            .await
            .unwrap()
            .is_some()
    );
    // The link is single-use, and earlier unused recovery tokens are dead.
    let replay = id_post_json(
        &h,
        "/identity/recover/options",
        None,
        json!({"token": token}),
    )
    .await;
    assert_eq!(replay.status, StatusCode::BAD_REQUEST);
    let earlier = id_post_json(
        &h,
        "/identity/recover/options",
        None,
        json!({"token": second_token}),
    )
    .await;
    assert_eq!(earlier.status, StatusCode::BAD_REQUEST);
    // Standing survives recovery.
    let standing =
        crate::authority::grants::entitlements_for_principal(&h.state.pool, &principal_id)
            .await
            .unwrap();
    assert_eq!(standing.len(), 1);
    h.finish().await;
}

#[tokio::test]
async fn oauth_consent_and_void_login_issue_grants_after_handoff() {
    let h = Harness::new().await;
    let auth = SoftAuth::p256();
    let (principal_id, _user_id, _id_cookie, operator_cookie) =
        bootstrap_admin(&h, &auth, "grants@example.com", "Grants").await;

    // Register a public OAuth client with a loopback redirect.
    let redirect = "http://localhost:9080/cb";
    let register = req(
        &h,
        "POST",
        "/oauth/register",
        Some(API_HOST),
        &[("content-type", "application/json")],
        Some(
            &json!({
                "redirect_uris": [redirect],
                "client_name": "handoff-test",
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(register.status, StatusCode::CREATED, "{}", register.text());
    let client_id = register.json()["client_id"].as_str().unwrap().to_string();
    let state = "oauth-state-1";
    let authorize_path = format!(
        "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&scope=project:read&state={}&code_challenge={}&code_challenge_method=S256&resource=noite:instance",
        urlencode(&client_id),
        urlencode(redirect),
        state,
        PKCE_CHALLENGE,
    );
    let consent_page = api_get(&h, &authorize_path, Some(&operator_cookie)).await;
    assert_eq!(
        consent_page.status,
        StatusCode::OK,
        "{}",
        consent_page.text()
    );
    assert!(consent_page.text().contains("action=\"/oauth/consent\""));

    let form = format!(
        "client_id={}&redirect_uri={}&state={}&code_challenge={}&code_challenge_method=S256&resource=noite:instance&scope=project:read&decision=allow",
        urlencode(&client_id),
        urlencode(redirect),
        state,
        PKCE_CHALLENGE,
    );
    let consent = api_post_form(&h, "/oauth/consent", Some(&operator_cookie), &form).await;
    assert_eq!(consent.status, StatusCode::FOUND, "{}", consent.text());
    let location = consent.location();
    assert!(location.starts_with(redirect), "{location}");
    let code = query_param(&location, "code").expect("oauth code");
    let token_form = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={}",
        urlencode(&code),
        urlencode(redirect),
        urlencode(&client_id),
        PKCE_VERIFIER,
    );
    let token_resp = req(
        &h,
        "POST",
        "/oauth/token",
        Some(API_HOST),
        &[("content-type", "application/x-www-form-urlencoded")],
        Some(&token_form),
    )
    .await;
    assert_eq!(token_resp.status, StatusCode::OK, "{}", token_resp.text());
    let access_token = token_resp.json()["access_token"]
        .as_str()
        .unwrap()
        .to_string();
    let access = crate::authority::authenticate(&h.state.pool, &access_token)
        .await
        .unwrap()
        .expect("oauth grant");
    assert_eq!(access.principal_id, principal_id);

    // Stock `void login` approval flow after the same handoff.
    let cli_state = "cli-state-1";
    let cli_redirect = format!("http://localhost:9/callback?state={cli_state}");
    let login_path = format!(
        "/auth/login?redirect={}&provider=noite&code_challenge={}&code_challenge_method=S256",
        urlencode(&cli_redirect),
        PKCE_CHALLENGE,
    );
    let cookie_header = format!("{OPERATOR_COOKIE}={operator_cookie}");
    let page = req(
        &h,
        "GET",
        &login_path,
        Some(API_HOST),
        &[
            ("cookie", &cookie_header),
            ("x-noite-client-ip", "203.0.113.9"),
        ],
        None,
    )
    .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.text());
    let text = page.text();
    assert!(text.contains("Approve this terminal"), "{text}");
    let marker = "Request <code>";
    let start = text.find(marker).expect("request id") + marker.len();
    let end = text[start..].find("</code>").expect("request id end") + start;
    let request_id = text[start..end].to_string();
    let decision = api_post_form(
        &h,
        "/auth/login/decision",
        Some(&operator_cookie),
        &format!("request_id={}&decision=allow", urlencode(&request_id)),
    )
    .await;
    assert_eq!(decision.status, StatusCode::OK, "{}", decision.text());
    let status = req(
        &h,
        "GET",
        &format!("/auth/cli/status?request_id={}", urlencode(&request_id)),
        Some(API_HOST),
        &[("x-noite-client-ip", "203.0.113.9")],
        None,
    )
    .await;
    assert_eq!(status.status, StatusCode::OK, "{}", status.text());
    let code = status.json()["code"].as_str().unwrap().to_string();
    let exchange = req(
        &h,
        "POST",
        "/auth/cli/token",
        Some(API_HOST),
        &[("content-type", "application/json")],
        Some(
            &json!({
                "code": code,
                "state": cli_state,
                "code_verifier": PKCE_VERIFIER,
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.text());
    let login_token = exchange.json()["token"].as_str().unwrap().to_string();
    let login_access = crate::authority::authenticate(&h.state.pool, &login_token)
        .await
        .unwrap()
        .expect("void login grant");
    assert_eq!(login_access.principal_id, principal_id);
    h.finish().await;
}

#[tokio::test]
async fn handoff_state_carries_tamper_proof_max_age() {
    let master = crate::host::master_key::test_key();
    let return_to = "https://api.example/auth/account";
    let (state, _nonce, _sid) = crate::authority::operator::create_handoff_state(
        &master,
        "oauth_authorize",
        return_to,
        Some(0),
    )
    .expect("handoff state");
    let verified =
        crate::authority::operator::verify_handoff_state(&master, &state).expect("verifies");
    assert_eq!(verified.max_age, Some(0));
    assert_eq!(verified.return_to, return_to);

    let (payload_part, mac) = state.split_once('.').expect("state shape");
    let payload_bytes = URL_SAFE_NO_PAD.decode(payload_part).expect("payload");
    let mut payload: Value = serde_json::from_slice(&payload_bytes).expect("json");
    assert_eq!(payload["max_age"], json!(0));
    payload["max_age"] = json!(3600);
    let forged = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).expect("encode")),
        mac
    );
    assert!(
        crate::authority::operator::verify_handoff_state(&master, &forged).is_none(),
        "tampered max_age must not verify"
    );
}

#[tokio::test]
async fn operator_authorize_enforces_max_age_freshness() {
    let h = Harness::new().await;
    let principal_id = "op-max-age";
    crate::authority::create_principal(&h.state.pool, principal_id, "operator", "Max Age")
        .await
        .unwrap();
    let user_id = seed_user(&h, "opmax@example.com", "Max Age").await;
    let mut conn = h.state.pool.acquire().await.unwrap();
    crate::authority::operator::link_identity(&mut conn, principal_id, &user_id)
        .await
        .unwrap();
    drop(conn);
    let return_to = format!("{API_ORIGIN}/auth/account");

    // max_age=0 always demands a passkey assertion after the handoff started.
    let existing = seed_session(&h, &user_id).await;
    let state0 = signed_handoff_state(&h, &return_to, Some(0));
    let path0 = format!(
        "/operator/authorize?return_to={}&state={}",
        urlencode(&return_to),
        urlencode(&state0)
    );
    let refused = id_get(&h, &path0, Some(&existing)).await;
    assert_eq!(refused.status, StatusCode::OK, "{}", refused.text());
    assert!(
        refused.text().contains("Verify with passkey"),
        "{}",
        refused.text()
    );
    let master = h.state.config.require_master_key().expect("master");
    let handoff = crate::authority::operator::verify_handoff_state(master, &state0)
        .expect("handoff verifies");
    let stepped = seed_session(&h, &user_id).await;
    let asserted_after = (handoff.issued_at + chrono::Duration::seconds(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    set_session_created_at(&h, &stepped, &asserted_after).await;
    let passed = id_get(&h, &path0, Some(&stepped)).await;
    assert_eq!(passed.status, StatusCode::FOUND, "{}", passed.text());
    assert!(
        passed
            .location()
            .starts_with(&format!("{API_ORIGIN}/auth/callback?")),
        "{}",
        passed.location()
    );

    // Stale passkey session for max_age=60: refused, then a fresh assertion
    // passes. An email-code session never passes, however new.
    let state60 = signed_handoff_state(&h, &return_to, Some(60));
    let path60 = format!(
        "/operator/authorize?return_to={}&state={}",
        urlencode(&return_to),
        urlencode(&state60)
    );
    let stale = seed_session(&h, &user_id).await;
    let old = (chrono::Utc::now() - chrono::Duration::seconds(120))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    set_session_created_at(&h, &stale, &old).await;
    let stale_refused = id_get(&h, &path60, Some(&stale)).await;
    assert_eq!(stale_refused.status, StatusCode::OK);
    assert!(
        stale_refused.text().contains("Verify with passkey"),
        "{}",
        stale_refused.text()
    );
    let fresh = seed_session(&h, &user_id).await;
    let fresh_passed = id_get(&h, &path60, Some(&fresh)).await;
    assert_eq!(
        fresh_passed.status,
        StatusCode::FOUND,
        "{}",
        fresh_passed.text()
    );

    let mut conn = h.state.pool.acquire().await.unwrap();
    let (_, email_token) = store::create_session(&mut conn, &user_id, store::AUTH_EMAIL_CODE)
        .await
        .unwrap();
    drop(conn);
    let email_new = (chrono::Utc::now() + chrono::Duration::seconds(2))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    set_session_created_at(&h, &email_token, &email_new).await;
    let email_refused = id_get(&h, &path60, Some(&email_token)).await;
    assert_eq!(email_refused.status, StatusCode::OK);
    assert!(
        email_refused.text().contains("Verify with passkey"),
        "{}",
        email_refused.text()
    );
    h.finish().await;
}

#[tokio::test]
async fn oidc_max_age_requires_fresh_passkey_and_mints_auth_time() {
    let h = Harness::new().await;
    let user_id = seed_user(&h, "maxage@example.com", "Max Age").await;
    let redirect = "https://app.example/callback";
    let (client_id, secret) =
        create_test_client(&h, "MaxAge App", false, vec![redirect], vec![], true).await;
    let secret = secret.expect("secret");
    let session = seed_session(&h, &user_id).await;
    let created_at = (chrono::Utc::now() - chrono::Duration::seconds(20))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    set_session_created_at(&h, &session, &created_at).await;
    let auth_time = crate::models::parse_time(&created_at)
        .expect("parse")
        .timestamp();
    let query = authorize_query(
        &client_id,
        redirect,
        "openid profile email",
        &[("max_age", "60")],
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
            ("redirect_uri", redirect),
            ("code_verifier", PKCE_VERIFIER),
        ],
    )
    .await;
    assert_eq!(token.status, StatusCode::OK, "{}", token.text());
    let id_token = token.json()["id_token"].as_str().unwrap().to_string();
    let jwks = id_get(&h, "/jwks", None).await.json();
    let claims = super::jwt::verify_jwt(&jwks, &id_token).expect("id token verifies");
    assert_eq!(claims["auth_time"], json!(auth_time));
    h.finish().await;
}

#[tokio::test]
async fn oidc_max_age_refuses_stale_email_and_zero_sessions() {
    let h = Harness::new().await;
    let user_id = seed_user(&h, "maxage2@example.com", "Max Age Two").await;
    let redirect = "https://maxage.example/callback";
    let (client_id, _secret) =
        create_test_client(&h, "MaxAge Two", true, vec![redirect], vec![], true).await;
    let session = seed_session(&h, &user_id).await;
    let query0 = authorize_query(&client_id, redirect, "openid", &[("max_age", "0")]);

    // A fresh session still cannot satisfy max_age=0: step-up forced.
    let zero = id_get(&h, &format!("/authorize?{query0}"), Some(&session)).await;
    assert_eq!(zero.status, StatusCode::FOUND, "{}", zero.text());
    let signin = zero.location();
    assert!(
        signin.starts_with(&format!("{ID_ORIGIN}/signin?next=")),
        "{signin}"
    );
    let parsed = reqwest::Url::parse(&signin).expect("url");
    let next = parsed
        .query_pairs()
        .find_map(|(k, v)| (k == "next").then(|| v.into_owned()))
        .expect("next");
    assert!(next.contains("max_age=0"), "{next}");
    assert!(next.contains("auth_ref="), "{next}");
    let stepped = seed_session(&h, &user_id).await;
    let later = (chrono::Utc::now() + chrono::Duration::seconds(2))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    set_session_created_at(&h, &stepped, &later).await;
    let continued = id_get(&h, &next, Some(&stepped)).await;
    assert_eq!(continued.status, StatusCode::OK, "{}", continued.text());
    assert!(
        continued.text().contains("Authorize"),
        "{}",
        continued.text()
    );

    // Stale passkey session for max_age=60 bounces to sign-in; fresh passes.
    let query60 = authorize_query(&client_id, redirect, "openid", &[("max_age", "60")]);
    let stale = seed_session(&h, &user_id).await;
    let old = (chrono::Utc::now() - chrono::Duration::seconds(120))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    set_session_created_at(&h, &stale, &old).await;
    let stale_res = id_get(&h, &format!("/authorize?{query60}"), Some(&stale)).await;
    assert_eq!(stale_res.status, StatusCode::FOUND, "{}", stale_res.text());
    assert!(
        stale_res
            .location()
            .starts_with(&format!("{ID_ORIGIN}/signin?next=")),
        "{}",
        stale_res.location()
    );
    let fresh = seed_session(&h, &user_id).await;
    let fresh_res = id_get(&h, &format!("/authorize?{query60}"), Some(&fresh)).await;
    assert_eq!(fresh_res.status, StatusCode::OK, "{}", fresh_res.text());
    assert!(
        fresh_res.text().contains("Authorize"),
        "{}",
        fresh_res.text()
    );

    // Email-code session never satisfies max_age, even when brand new.
    let mut conn = h.state.pool.acquire().await.unwrap();
    let (_, email_token) = store::create_session(&mut conn, &user_id, store::AUTH_EMAIL_CODE)
        .await
        .unwrap();
    drop(conn);
    let email_res = id_get(&h, &format!("/authorize?{query60}"), Some(&email_token)).await;
    assert_eq!(email_res.status, StatusCode::FOUND, "{}", email_res.text());
    assert!(
        email_res
            .location()
            .starts_with(&format!("{ID_ORIGIN}/signin?next=")),
        "{}",
        email_res.location()
    );

    // Consent POST re-checks max_age: a stale session cannot mint a code.
    let stale_consent = seed_session(&h, &user_id).await;
    let old = (chrono::Utc::now() - chrono::Duration::seconds(120))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    set_session_created_at(&h, &stale_consent, &old).await;
    let stale_form = format!(
        "{}&max_age=60&decision=allow",
        authorize_query(&client_id, redirect, "openid", &[])
    );
    let stale_res = req(
        &h,
        "POST",
        "/consent",
        Some(ID_HOST),
        &[
            ("content-type", "application/x-www-form-urlencoded"),
            ("origin", ID_ORIGIN),
            (
                "cookie",
                &format!("{}={stale_consent}", store::SESSION_COOKIE),
            ),
        ],
        Some(&stale_form),
    )
    .await;
    assert_eq!(stale_res.status, StatusCode::FOUND);
    assert!(
        stale_res.location().contains("error=login_required"),
        "{}",
        stale_res.location()
    );

    // max_age=0 consent requires the signed continuation token; a forged
    // POST without it is refused even for a brand-new session.
    let zero_form = format!(
        "{}&max_age=0&decision=allow",
        authorize_query(&client_id, redirect, "openid", &[])
    );
    let zero_res = req(
        &h,
        "POST",
        "/consent",
        Some(ID_HOST),
        &[
            ("content-type", "application/x-www-form-urlencoded"),
            ("origin", ID_ORIGIN),
            (
                "cookie",
                &format!("{}={fresh}", store::SESSION_COOKIE),
            ),
        ],
        Some(&zero_form),
    )
    .await;
    assert_eq!(zero_res.status, StatusCode::FOUND);
    assert!(
        zero_res.location().contains("error=login_required"),
        "{}",
        zero_res.location()
    );

    // Malformed max_age is an invalid_request redirect.
    let bad_query = authorize_query(&client_id, redirect, "openid", &[("max_age", "-1")]);
    let bad = id_get(&h, &format!("/authorize?{bad_query}"), Some(&session)).await;
    assert_eq!(bad.status, StatusCode::FOUND);
    assert!(
        bad.location().starts_with(redirect) && bad.location().contains("error=invalid_request"),
        "{}",
        bad.location()
    );
    h.finish().await;
}
