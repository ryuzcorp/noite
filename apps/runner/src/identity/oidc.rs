//! Standards-compliant OIDC provider on `id.<base>`: discovery, authorization
//! code + PKCE S256, token (code and rotating refresh), userinfo, JWKS and
//! end-session. Scopes `openid profile email groups` map to the Pocket ID
//! claims; clients are admin-managed with Pocket ID wildcard redirect rules
//! and group restrictions; first use per client shows a consent screen.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, HeaderValue, Request, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    Form, Json,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::config::Config;
use crate::AppState;

use super::jwt;
use super::pages::{
    id_token_hint_matches, identity_cookie, identity_origin, same_origin_or_fetch_site,
};
use super::redirect;
use super::store::{
    self, Client, KNOWN_SCOPES, SCOPE_EMAIL, SCOPE_GROUPS, SCOPE_OPENID, SCOPE_PROFILE,
};

/// Middleware adding permissive CORS to the server-to-server OIDC endpoints
// (Pocket ID publishes `Access-Control-Allow-Origin: *` on these so
// browser-only apps can call them; no cookies are involved).
async fn oidc_cors(req: Request<axum::body::Body>, next: Next) -> Response {
    if req.method() == axum::http::Method::OPTIONS {
        let mut res = StatusCode::NO_CONTENT.into_response();
        let h = res.headers_mut();
        h.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, OPTIONS"),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("authorization, content-type"),
        );
        return res;
    }
    let mut res = next.run(req).await;
    res.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    res
}

pub fn oidc_router(state: &AppState) -> axum::Router<AppState> {
    use axum::routing::{get, post};
    let _ = state;
    axum::Router::new()
        .route("/.well-known/openid-configuration", get(discovery))
        .route("/.well-known/jwks.json", get(jwks_endpoint))
        .route("/jwks", get(jwks_endpoint))
        .route("/authorize", get(authorize))
        .route("/consent", post(consent))
        .route("/token", post(token_endpoint))
        .route("/userinfo", get(userinfo_get).post(userinfo_post))
        .route("/end_session", get(end_session_get).post(end_session_post))
        .layer(middleware::from_fn(oidc_cors))
}

#[derive(Debug, Serialize)]
struct OAuthError {
    error: &'static str,
    error_description: &'static str,
}

fn oauth_error(status: StatusCode, error: &'static str, desc: &'static str) -> Response {
    let mut res = (
        status,
        Json(OAuthError {
            error,
            error_description: desc,
        }),
    )
        .into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn no_store_json(value: Value) -> Response {
    let mut res = Json(value).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res.headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    res
}

async fn discovery(State(state): State<AppState>) -> Response {
    let issuer = state.config.public_identity_origin();
    let doc = json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/token"),
        "userinfo_endpoint": format!("{issuer}/userinfo"),
        "jwks_uri": format!("{issuer}/jwks"),
        "end_session_endpoint": format!("{issuer}/end_session"),
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["ES256"],
        "scopes_supported": ["openid", "profile", "email", "groups"],
        "claims_supported": [
            "sub", "iss", "aud", "exp", "iat", "auth_time", "nonce",
            "email", "email_verified", "name", "preferred_username", "groups"
        ],
        "token_endpoint_auth_methods_supported": [
            "client_secret_basic", "client_secret_post", "none"
        ],
        "code_challenge_methods_supported": ["S256"],
        "claims_parameter_supported": false,
        "request_parameter_supported": false,
        "request_uri_parameter_supported": false,
    });
    let mut res = Json(doc).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

async fn jwks_endpoint(State(state): State<AppState>) -> Response {
    // Pocket ID creates its signing key on first start: ensure the active
    // key exists before publishing so discovery/JWKS never serves an empty
    // key set on a fresh install.
    if let Ok(master) = state.config.require_master_key() {
        if let Err(e) = jwt::ensure_signing_key(&state.pool, master).await {
            tracing::error!(
                error = format!("{e:#}"),
                "identity signing key ensure failed"
            );
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity signing key unavailable",
            );
        }
    }
    match jwt::jwks(&state.pool).await {
        Ok(doc) => {
            let mut res = Json(doc).into_response();
            res.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=60"),
            );
            res
        }
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "identity jwks lookup failed");
            oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Authorize
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct AuthorizeRequest {
    client_id: String,
    redirect_uri: String,
    response_type: String,
    scopes: Vec<String>,
    state: Option<String>,
    nonce: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    prompts: Vec<String>,
    max_age: Option<u64>,
    auth_ref: Option<String>,
    auth_ref_scope: Option<String>,
}

enum AuthzError {
    BadRedirect(&'static str),
    Redirect(&'static str, &'static str),
}

fn param(map: &HashMap<String, String>, key: &str) -> Option<String> {
    map.get(key).cloned().filter(|v| !v.is_empty())
}

fn filter_scopes(raw: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(raw) = raw {
        for s in raw.split_whitespace() {
            if KNOWN_SCOPES.contains(&s) && !out.iter().any(|x: &String| x == s) {
                out.push(s.to_string());
            }
        }
    }
    out
}

#[allow(clippy::result_large_err)]
async fn client_by_id(state: &AppState, id: &str) -> Result<Option<Client>, Response> {
    store::get_client(&state.pool, id).await.map_err(|e| {
        tracing::error!(error = format!("{e:#}"), "identity client lookup failed");
        oauth_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Identity authority unavailable",
        )
    })
}

fn validate_authorize(
    state: &AppState,
    client: &Client,
    map: &HashMap<String, String>,
) -> Result<AuthorizeRequest, AuthzError> {
    let redirect_uri =
        param(map, "redirect_uri").ok_or(AuthzError::BadRedirect("redirect_uri is required"))?;
    if !redirect::matches_any(&client.redirect_uris, &redirect_uri) {
        return Err(AuthzError::BadRedirect(
            "redirect_uri is not registered for this client",
        ));
    }
    let response_type = param(map, "response_type").unwrap_or_default();
    if response_type != "code" {
        return Err(AuthzError::Redirect(
            "unsupported_response_type",
            "response_type must be code",
        ));
    }
    let code_challenge = param(map, "code_challenge");
    let code_challenge_method = param(map, "code_challenge_method");
    match &code_challenge {
        Some(challenge) => {
            let method_ok = code_challenge_method.as_deref() == Some("S256");
            if !method_ok || !crate::authority::oauth::pkce_shapes_ok(challenge, Some("S256")) {
                return Err(AuthzError::Redirect(
                    "invalid_request",
                    "PKCE S256 is required",
                ));
            }
        }
        None => {
            if client.public {
                return Err(AuthzError::Redirect(
                    "invalid_request",
                    "PKCE S256 is required for public clients",
                ));
            }
        }
    }
    let nonce = param(map, "nonce");
    if nonce.as_ref().is_some_and(|n| n.len() > 512) {
        return Err(AuthzError::Redirect("invalid_request", "nonce is too long"));
    }
    let state_val = param(map, "state");
    if state_val.as_ref().is_some_and(|s| s.len() > 1024) {
        return Err(AuthzError::Redirect("invalid_request", "state is too long"));
    }
    let prompts: Vec<String> = param(map, "prompt")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    for p in &prompts {
        if !matches!(p.as_str(), "none" | "login" | "consent" | "select_account") {
            return Err(AuthzError::Redirect(
                "invalid_request",
                "unknown prompt value",
            ));
        }
    }
    if prompts.iter().any(|p| p == "none") && prompts.len() > 1 {
        return Err(AuthzError::Redirect(
            "invalid_request",
            "prompt=none cannot be combined",
        ));
    }
    let max_age = super::parse_max_age(map.get("max_age").map(String::as_str)).map_err(|()| {
        AuthzError::Redirect("invalid_request", "max_age must be a non-negative integer")
    })?;
    let scopes = filter_scopes(map.get("scope").map(String::as_str));
    let _ = state;
    Ok(AuthorizeRequest {
        client_id: client.id.clone(),
        redirect_uri,
        response_type,
        scopes,
        state: state_val,
        nonce,
        code_challenge,
        code_challenge_method,
        prompts,
        max_age,
        auth_ref: param(map, "auth_ref"),
        auth_ref_scope: param(map, "auth_ref_scope"),
    })
}

fn append_query(base: &str, pairs: &[(&str, &str)]) -> Option<String> {
    let mut url = reqwest::Url::parse(base).ok()?;
    {
        let mut qp = url.query_pairs_mut();
        for (k, v) in pairs {
            qp.append_pair(k, v);
        }
    }
    Some(url.to_string())
}

fn error_redirect(req: &AuthorizeRequest, error: &str, desc: &str) -> Response {
    let mut pairs: Vec<(&str, &str)> = vec![("error", error), ("error_description", desc)];
    if let Some(state) = &req.state {
        pairs.push(("state", state));
    }
    match append_query(&req.redirect_uri, &pairs) {
        Some(loc) => redirect_response(loc),
        None => oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "invalid redirect_uri",
        ),
    }
}

fn redirect_response(location: String) -> Response {
    let mut res = StatusCode::FOUND.into_response();
    match HeaderValue::from_str(&location) {
        Ok(v) => {
            res.headers_mut().insert(header::LOCATION, v);
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
        Err(_) => oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "invalid redirect",
        ),
    }
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn html_page(title: &str, body: &str) -> Response {
    html_page_with_form_action(title, body, "")
}

fn html_page_with_form_action(title: &str, body: &str, extra_form_action: &str) -> Response {
    let nonce = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8; 16]>());
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{title} · Noite ID</title>\
         <style nonce=\"{nonce}\">body{{font-family:system-ui,sans-serif;max-width:36rem;margin:4rem auto;padding:0 1rem;line-height:1.5}}button{{font-size:1rem;padding:.5rem 1rem;cursor:pointer}}input{{font-size:1rem;padding:.4rem;width:100%;box-sizing:border-box}}.meta{{color:#555;font-size:.85rem}}</style>\
         </head><body><main>{body}</main></body></html>"
    );
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "same-origin"),
            (
                header::CONTENT_SECURITY_POLICY,
                &format!(
                    "default-src 'none'; style-src 'nonce-{nonce}'; img-src 'none'; \
                     frame-ancestors 'none'; base-uri 'none'; form-action 'self'{extra_form_action}"
                ),
            ),
        ],
        Html(html),
    )
        .into_response()
}

fn hidden(name: &str, value: &str) -> String {
    format!(
        "<input type=\"hidden\" name=\"{}\" value=\"{}\">",
        escape_html(name),
        escape_html(value)
    )
}

fn consent_page(
    state: &AppState,
    client: &Client,
    user: &store::User,
    req: &AuthorizeRequest,
) -> Response {
    let mut fields = String::new();
    fields.push_str(&hidden("client_id", &req.client_id));
    fields.push_str(&hidden("redirect_uri", &req.redirect_uri));
    fields.push_str(&hidden("response_type", &req.response_type));
    fields.push_str(&hidden("scope", &req.scopes.join(" ")));
    if let Some(s) = &req.state {
        fields.push_str(&hidden("state", s));
    }
    if let Some(n) = &req.nonce {
        fields.push_str(&hidden("nonce", n));
    }
    if let Some(c) = &req.code_challenge {
        fields.push_str(&hidden("code_challenge", c));
    }
    if let Some(m) = &req.code_challenge_method {
        fields.push_str(&hidden("code_challenge_method", m));
    }
    if let Some(max_age) = req.max_age {
        fields.push_str(&hidden("max_age", &max_age.to_string()));
    }
    if let Some(token) = &req.auth_ref {
        fields.push_str(&hidden("auth_ref", token));
    }
    if let Some(scope) = &req.auth_ref_scope {
        fields.push_str(&hidden("auth_ref_scope", scope));
    }
    let scope_list: String = req
        .scopes
        .iter()
        .map(|s| format!("<li>{}</li>", escape_html(s)))
        .collect();
    let who = if user.name.is_empty() {
        escape_html(&user.preferred_username())
    } else {
        escape_html(&user.name)
    };
    let body = format!(
        "<h1>Authorize {client}</h1>\
         <p>Signed in as {who} ({email}).</p>\
         <p><b>{client}</b> is asking to sign you in with these scopes:</p>\
         <ul>{scope_list}</ul>\
         <form method=\"post\" action=\"/consent\">{fields}\
         <button name=\"decision\" value=\"allow\">Allow</button> \
         <button name=\"decision\" value=\"deny\">Deny</button></form>",
        client = escape_html(&client.name),
        who = who,
        email = escape_html(&user.email),
        scope_list = scope_list,
        fields = fields,
    );
    let _ = state;
    let extra = super::validated_form_origin(&req.redirect_uri)
        .map(|origin| format!(" {origin}"))
        .unwrap_or_default();
    html_page_with_form_action(&format!("Authorize {}", client.name), &body, &extra)
}

async fn authorize(
    State(state): State<AppState>,
    Query(map): Query<HashMap<String, String>>,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    let Some(client_id) = param(&map, "client_id").filter(|s| s.len() <= 256) else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "client_id is required",
        );
    };
    let client = match client_by_id(&state, &client_id).await {
        Ok(Some(client)) => client,
        Ok(None) => {
            return oauth_error(StatusCode::BAD_REQUEST, "invalid_client", "unknown client");
        }
        Err(res) => return res,
    };
    let mut req = match validate_authorize(&state, &client, &map) {
        Ok(req) => req,
        Err(AuthzError::BadRedirect(msg)) => {
            return html_page(
                "Sign-in failed",
                &format!("<h1>Sign-in failed</h1><p>{}</p>", escape_html(msg)),
            );
        }
        Err(AuthzError::Redirect(error, desc)) => {
            // We need redirect_uri (validated) to attach the error.
            let Some(redirect_uri) = param(&map, "redirect_uri") else {
                return oauth_error(StatusCode::BAD_REQUEST, error, desc);
            };
            let tmp = AuthorizeRequest {
                client_id: client.id.clone(),
                redirect_uri,
                response_type: "code".into(),
                scopes: Vec::new(),
                state: param(&map, "state"),
                nonce: None,
                code_challenge: None,
                code_challenge_method: None,
                prompts: Vec::new(),
                max_age: None,
                auth_ref: None,
                auth_ref_scope: None,
            };
            return error_redirect(&tmp, error, desc);
        }
    };
    let session = match identity_cookie(&headers) {
        Some(token) => match store::load_session(&state.pool, &token).await {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(
                    error = format!("{e:#}"),
                    "identity authorize session lookup failed"
                );
                return oauth_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "server_error",
                    "Identity authority unavailable",
                );
            }
        },
        None => None,
    };
    let path_and_query = uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/authorize");
    let origin = identity_origin(&state);
    if req.max_age.is_some() {
        req.auth_ref = super::fresh_ref_token(path_and_query).map(str::to_string);
        req.auth_ref_scope = req
            .auth_ref
            .as_ref()
            .map(|_| path_and_query.to_string());
    }
    let max_age_login = match (req.max_age, &session) {
        (Some(max_age), Some(session)) => {
            let flow_started = if max_age == 0 {
                state.config.require_master_key().ok().and_then(|master| {
                    super::verify_fresh_ref(
                        master,
                        &origin,
                        super::OIDC_AUTHORIZE_FLOW,
                        path_and_query,
                        max_age,
                    )
                })
            } else {
                None
            };
            !super::session_satisfies_max_age(session, max_age, chrono::Utc::now(), flow_started)
        }
        (Some(_), None) => true,
        (None, _) => false,
    };
    let needs_login =
        session.is_none() || req.prompts.iter().any(|p| p == "login") || max_age_login;
    if needs_login {
        if req.prompts.iter().any(|p| p == "none") {
            return error_redirect(&req, "login_required", "Sign-in is required");
        }
        // Strip `prompt=login` from the return URL so the post-login
        // authorize request does not loop, and bind max_age=0's step-up to
        // this authorization request with a signed start-time reference.
        let stripped = filter_prompt_login(path_and_query);
        let next = if req.max_age == Some(0) {
            let master = match state.config.require_master_key() {
                Ok(master) => master,
                Err(_) => {
                    return oauth_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "server_error",
                        "Identity authority unavailable",
                    );
                }
            };
            if super::verify_fresh_ref(
                master,
                &origin,
                super::OIDC_AUTHORIZE_FLOW,
                path_and_query,
                0,
            )
            .is_some()
            {
                path_and_query.to_string()
            } else {
                match super::add_fresh_ref(
                    master,
                    &origin,
                    super::OIDC_AUTHORIZE_FLOW,
                    &stripped,
                    0,
                ) {
                    Ok(next) => next,
                    Err(_) => {
                        return oauth_error(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "server_error",
                            "Identity authority unavailable",
                        );
                    }
                }
            }
        } else {
            stripped
        };
        let Ok(mut target) = reqwest::Url::parse(&origin) else {
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "bad identity origin",
            );
        };
        target.set_path("/signin");
        target.query_pairs_mut().append_pair("next", &next);
        return redirect_response(target.to_string());
    }
    let session = session.expect("checked above");
    let allowed = match store::client_allows_user(&state.pool, &client, &session.user.id).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "identity authorize group check failed"
            );
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    };
    if !allowed {
        return error_redirect(
            &req,
            "access_denied",
            "User is not allowed to use this application",
        );
    }
    let existing = match store::consent_scopes(&state.pool, &client.id, &session.user.id).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "identity consent lookup failed");
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    };
    let has_consent = existing
        .as_ref()
        .is_some_and(|granted| req.scopes.iter().all(|s| granted.iter().any(|g| g == s)));
    let force_consent = req.prompts.iter().any(|p| p == "consent");
    if force_consent || !has_consent {
        if req.prompts.iter().any(|p| p == "none") {
            return error_redirect(
                &req,
                "consent_required",
                "The user has not consented to this application",
            );
        }
        return consent_page(&state, &client, &session.user, &req);
    }
    issue_code_redirect(&state, &client, &session, &req).await
}

fn filter_prompt_login(path_and_query: &str) -> String {
    let Some((path, query)) = path_and_query.split_once('?') else {
        return path_and_query.to_string();
    };
    let Ok(mut pairs) = reqwest::Url::parse(&format!("http://x/?{query}")).map(|u| {
        u.query_pairs()
            .filter(|(k, v)| !(k == "prompt" && v.split_whitespace().any(|p| p == "login")))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect::<Vec<_>>()
    }) else {
        return path_and_query.to_string();
    };
    // Drop prompt entirely if it only carried `login`.
    if let Some((_, v)) = pairs.iter_mut().find(|(k, _)| k == "prompt") {
        *v = v
            .split_whitespace()
            .filter(|p| !["login", "none"].contains(p))
            .collect::<Vec<_>>()
            .join(" ");
    }
    pairs.retain(|(k, v)| !(k == "prompt" && v.is_empty()));
    let encoded = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", url_component(k), url_component(v)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{path}?{encoded}")
}

fn url_component(raw: &str) -> String {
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

async fn issue_code_redirect(
    state: &AppState,
    client: &Client,
    session: &store::SessionUser,
    req: &AuthorizeRequest,
) -> Response {
    let user = &session.user;
    let auth_time = super::session_auth_time(session);
    let mut tx = match state.pool.begin_with("BEGIN IMMEDIATE").await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "identity auth code tx failed");
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    };
    let code = match store::mint_auth_code(
        &mut tx,
        &store::NewAuthCode {
            client_id: &client.id,
            user_id: &user.id,
            redirect_uri: &req.redirect_uri,
            scopes: &req.scopes,
            nonce: req.nonce.as_deref(),
            code_challenge: req.code_challenge.as_deref(),
            code_challenge_method: req.code_challenge_method.as_deref(),
            auth_time,
        },
    )
    .await
    {
        Ok(code) => code,
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "identity auth code mint failed");
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    };
    if let Err(e) = tx.commit().await {
        tracing::error!(error = format!("{e:#}"), "identity auth code commit failed");
        return oauth_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Identity authority unavailable",
        );
    }
    let mut pairs: Vec<(&str, &str)> = vec![("code", &code)];
    if let Some(s) = &req.state {
        pairs.push(("state", s));
    }
    match append_query(&req.redirect_uri, &pairs) {
        Some(loc) => redirect_response(loc),
        None => oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "bad redirect",
        ),
    }
}

async fn consent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    // Same-origin form check when the browser sends Origin.
    let origin = identity_origin(&state);
    if let Some(req_origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        if req_origin != origin {
            return oauth_error(
                StatusCode::FORBIDDEN,
                "invalid_request",
                "cross-origin consent refused",
            );
        }
    }
    let session = match identity_cookie(&headers) {
        Some(token) => match store::load_session(&state.pool, &token).await {
            Ok(s) => s,
            Err(_) => {
                return oauth_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "server_error",
                    "Identity authority unavailable",
                );
            }
        },
        None => None,
    };
    let Some(session) = session else {
        return oauth_error(
            StatusCode::UNAUTHORIZED,
            "login_required",
            "Sign-in is required",
        );
    };
    let Some(client_id) = param(&form, "client_id").filter(|s| s.len() <= 256) else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "client_id is required",
        );
    };
    let client = match client_by_id(&state, &client_id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return oauth_error(StatusCode::BAD_REQUEST, "invalid_client", "unknown client")
        }
        Err(r) => return r,
    };
    let req = match validate_authorize(&state, &client, &form) {
        Ok(r) => r,
        Err(AuthzError::BadRedirect(msg)) => {
            return oauth_error(StatusCode::BAD_REQUEST, "invalid_request", msg);
        }
        Err(AuthzError::Redirect(error, desc)) => {
            return oauth_error(StatusCode::BAD_REQUEST, error, desc);
        }
    };
    let allowed = match store::client_allows_user(&state.pool, &client, &session.user.id).await {
        Ok(v) => v,
        Err(_) => {
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    };
    if !allowed {
        return error_redirect(
            &req,
            "access_denied",
            "User is not allowed to use this application",
        );
    }
    if form.get("decision").map(String::as_str) != Some("allow") {
        return error_redirect(&req, "access_denied", "The user denied the request");
    }
    if let Some(max_age) = req.max_age {
        let master = match state.config.require_master_key() {
            Ok(master) => master,
            Err(_) => {
                return oauth_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "server_error",
                    "Identity authority unavailable",
                );
            }
        };
        let scope_fields = [
            ("client_id", Some(client_id.as_str())),
            ("redirect_uri", Some(req.redirect_uri.as_str())),
            ("response_type", Some("code")),
            ("state", req.state.as_deref()),
            ("nonce", req.nonce.as_deref()),
            ("code_challenge", req.code_challenge.as_deref()),
            ("code_challenge_method", req.code_challenge_method.as_deref()),
        ];
        let scope_ok = |scope: &str| {
            super::fresh_ref_scope_matches(scope, "/authorize", &scope_fields)
        };
        let flow_started = if max_age == 0 {
            let (Some(token), Some(scope)) =
                (req.auth_ref.as_deref(), req.auth_ref_scope.as_deref())
            else {
                return error_redirect(&req, "login_required", "Sign-in is required");
            };
            if !scope_ok(scope) {
                return error_redirect(&req, "login_required", "Sign-in is required");
            }
            match super::verify_fresh_ref_token(
                master,
                &origin,
                super::OIDC_AUTHORIZE_FLOW,
                scope,
                0,
                token,
            ) {
                Some(start) => Some(start),
                None => return error_redirect(&req, "login_required", "Sign-in is required"),
            }
        } else {
            if let Some(token) = req.auth_ref.as_deref() {
                let Some(scope) = req.auth_ref_scope.as_deref() else {
                    return error_redirect(&req, "login_required", "Sign-in is required");
                };
                if !scope_ok(scope)
                    || super::verify_fresh_ref_token(
                        master,
                        &origin,
                        super::OIDC_AUTHORIZE_FLOW,
                        scope,
                        max_age,
                        token,
                    )
                    .is_none()
                {
                    return error_redirect(&req, "login_required", "Sign-in is required");
                }
            }
            None
        };
        if !super::session_satisfies_max_age(
            &session,
            max_age,
            chrono::Utc::now(),
            flow_started,
        ) {
            return error_redirect(
                &req,
                "login_required",
                "Authentication is too old; sign in again",
            );
        }
    }
    let mut tx = match state.pool.begin_with("BEGIN IMMEDIATE").await {
        Ok(tx) => tx,
        Err(_) => {
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    };
    if store::save_consent(&mut tx, &client.id, &session.user.id, &req.scopes)
        .await
        .is_err()
    {
        return oauth_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Identity authority unavailable",
        );
    }
    let auth_time = super::session_auth_time(&session);
    let code = match store::mint_auth_code(
        &mut tx,
        &store::NewAuthCode {
            client_id: &client.id,
            user_id: &session.user.id,
            redirect_uri: &req.redirect_uri,
            scopes: &req.scopes,
            nonce: req.nonce.as_deref(),
            code_challenge: req.code_challenge.as_deref(),
            code_challenge_method: req.code_challenge_method.as_deref(),
            auth_time,
        },
    )
    .await
    {
        Ok(code) => code,
        Err(_) => {
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    };
    if tx.commit().await.is_err() {
        return oauth_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Identity authority unavailable",
        );
    }
    let mut pairs: Vec<(&str, &str)> = vec![("code", &code)];
    if let Some(s) = &req.state {
        pairs.push(("state", s));
    }
    match append_query(&req.redirect_uri, &pairs) {
        Some(loc) => redirect_response(loc),
        None => oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "bad redirect",
        ),
    }
}

// ---------------------------------------------------------------------------
// Token endpoint
// ---------------------------------------------------------------------------

#[derive(Debug, Default, serde::Deserialize)]
struct TokenForm {
    #[serde(default)]
    grant_type: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    redirect_uri: Option<String>,
    #[serde(default)]
    code_verifier: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    access_token: Option<String>,
}

fn basic_credentials(headers: &HeaderMap) -> Result<Option<(String, String)>, ()> {
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return Ok(None);
    };
    let Some(encoded) = value
        .strip_prefix("Basic ")
        .or_else(|| value.strip_prefix("basic "))
    else {
        return Ok(None);
    };
    let decoded = STANDARD.decode(encoded.trim()).map_err(|_| ())?;
    let decoded = String::from_utf8(decoded).map_err(|_| ())?;
    let (id, secret) = decoded.split_once(':').ok_or(())?;
    Ok(Some((percent_decode(id), percent_decode(secret))))
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(hex) = hex {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[allow(clippy::result_large_err)]
async fn authenticate_client(
    state: &AppState,
    headers: &HeaderMap,
    form: &TokenForm,
) -> Result<Client, Response> {
    let basic = basic_credentials(headers).map_err(|_| {
        oauth_error(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "Malformed client credentials",
        )
    })?;
    let form_has_secret = form.client_secret.as_deref().is_some_and(|s| !s.is_empty());
    if basic.is_some() && form_has_secret {
        return Err(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Multiple client authentication methods",
        ));
    }
    let (client_id, presented_secret, used_basic) = match basic {
        Some((id, secret)) => (id, Some(secret), true),
        None => (
            form.client_id.clone().unwrap_or_default(),
            form.client_secret.clone().filter(|s| !s.is_empty()),
            false,
        ),
    };
    if client_id.is_empty() || client_id.len() > 256 {
        return Err(oauth_error(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "Client authentication required",
        ));
    }
    let client = match client_by_id(state, &client_id).await? {
        Some(c) => c,
        None => {
            return Err(invalid_client_response());
        }
    };
    if client.public {
        // Public clients authenticate with PKCE only; a presented secret or
        // Basic header is a misconfiguration and is refused.
        if presented_secret.is_some() || used_basic {
            return Err(invalid_client_response());
        }
        return Ok(client);
    }
    let Some(secret) = presented_secret else {
        return Err(invalid_client_response());
    };
    let expected = client.secret_hash.clone().unwrap_or_default();
    let got = store::digest(&secret);
    if expected.is_empty()
        || !constant_time_eq::constant_time_eq(expected.as_bytes(), got.as_bytes())
    {
        return Err(invalid_client_response());
    }
    Ok(client)
}

fn invalid_client_response() -> Response {
    let mut res = oauth_error(
        StatusCode::UNAUTHORIZED,
        "invalid_client",
        "Client authentication failed",
    );
    res.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"Noite ID\""),
    );
    res
}

fn id_token_claims(
    state: &AppState,
    user: &store::User,
    scopes: &[String],
    groups: &[String],
    aud: &str,
    nonce: Option<&str>,
    auth_time: i64,
) -> Value {
    let now = chrono::Utc::now().timestamp();
    let mut claims = Map::new();
    claims.insert("iss".into(), json!(identity_origin(state)));
    claims.insert("sub".into(), json!(user.id));
    claims.insert("aud".into(), json!(aud));
    claims.insert("exp".into(), json!(now + store::ID_TOKEN_TTL_SECS));
    claims.insert("iat".into(), json!(now));
    claims.insert("auth_time".into(), json!(auth_time));
    if let Some(nonce) = nonce {
        claims.insert("nonce".into(), json!(nonce));
    }
    claims.extend(scoped_claims(user, scopes, groups));
    Value::Object(claims)
}

fn scoped_claims(user: &store::User, scopes: &[String], groups: &[String]) -> Map<String, Value> {
    let mut claims = Map::new();
    if scopes.iter().any(|s| s == SCOPE_PROFILE) {
        if !user.name.is_empty() {
            claims.insert("name".into(), json!(user.name));
        }
        claims.insert(
            "preferred_username".into(),
            json!(user.preferred_username()),
        );
    }
    if scopes.iter().any(|s| s == SCOPE_EMAIL) && !user.email.is_empty() {
        claims.insert("email".into(), json!(user.email));
        claims.insert("email_verified".into(), json!(user.email_verified));
    }
    if scopes.iter().any(|s| s == SCOPE_GROUPS) {
        claims.insert("groups".into(), json!(groups));
    }
    claims
}

#[allow(clippy::result_large_err, clippy::too_many_arguments)]
async fn mint_tokens_for(
    state: &AppState,
    conn: &mut sqlx::SqliteConnection,
    signing_key: &jwt::ActiveKey,
    client: &Client,
    user: &store::User,
    scopes: &[String],
    nonce: Option<&str>,
    auth_time: i64,
    family_id: Option<&str>,
) -> Result<Value, Response> {
    let access_token = store::mint_access_token(conn, &client.id, &user.id, scopes)
        .await
        .map_err(|e| {
            tracing::error!(
                error = format!("{e:#}"),
                "identity access token mint failed"
            );
            oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            )
        })?;
    let refresh_token =
        store::mint_refresh_token(conn, family_id, &client.id, &user.id, scopes, auth_time)
            .await
        .map_err(|e| {
            tracing::error!(
                error = format!("{e:#}"),
                "identity refresh token mint failed"
            );
            oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            )
        })?;
    let mut body = Map::new();
    body.insert("access_token".into(), json!(access_token));
    body.insert("token_type".into(), json!("Bearer"));
    body.insert("expires_in".into(), json!(store::ACCESS_TOKEN_TTL_SECS));
    body.insert("refresh_token".into(), json!(refresh_token));
    body.insert("scope".into(), json!(scopes.join(" ")));
    if scopes.iter().any(|s| s == SCOPE_OPENID) {
        let groups = store::user_group_names_conn(&mut *conn, &user.id)
            .await
            .map_err(|e| {
                tracing::error!(error = format!("{e:#}"), "identity groups lookup failed");
                oauth_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "server_error",
                    "Identity authority unavailable",
                )
            })?;
        let claims = id_token_claims(state, user, scopes, &groups, &client.id, nonce, auth_time);
        let id_token = jwt::sign_jwt(signing_key, &claims).map_err(|e| {
            tracing::error!(error = format!("{e:#}"), "identity id token sign failed");
            oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity signing key unavailable",
            )
        })?;
        body.insert("id_token".into(), json!(id_token));
    }
    Ok(Value::Object(body))
}

async fn token_endpoint(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<TokenForm>,
) -> Response {
    let client = match authenticate_client(&state, &headers, &form).await {
        Ok(client) => client,
        Err(res) => return res,
    };
    // Load the signing key before opening the write transaction: key
    // generation/rotation writes must not contend with the token tx.
    let master = match state.config.require_master_key() {
        Ok(master) => master,
        Err(_) => {
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity signing key unavailable",
            );
        }
    };
    let signing_key = match jwt::ensure_signing_key(&state.pool, master).await {
        Ok(key) => key,
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "identity signing key unavailable");
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity signing key unavailable",
            );
        }
    };
    match form.grant_type.as_deref().unwrap_or_default() {
        "authorization_code" => {
            authorization_code_grant(&state, &client, &form, &signing_key).await
        }
        "refresh_token" => refresh_token_grant(&state, &client, &form, &signing_key).await,
        "" => oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "grant_type is required",
        ),
        _ => oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "Unsupported grant type",
        ),
    }
}

async fn authorization_code_grant(
    state: &AppState,
    client: &Client,
    form: &TokenForm,
    signing_key: &jwt::ActiveKey,
) -> Response {
    let Some(code) = form
        .code
        .clone()
        .filter(|c| !c.is_empty() && c.len() <= 512)
    else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "code is required",
        );
    };
    let Some(redirect_uri) = form.redirect_uri.clone().filter(|v| !v.is_empty()) else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "redirect_uri is required",
        );
    };
    let mut tx = match state.pool.begin_with("BEGIN IMMEDIATE").await {
        Ok(tx) => tx,
        Err(_) => {
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    };
    let claims = match store::consume_auth_code(&mut tx, &code).await {
        Ok(Some(claims)) => claims,
        Ok(None) => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "Invalid or expired code",
            );
        }
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "identity code consume failed");
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    };
    if claims.client_id != client.id || claims.redirect_uri != redirect_uri {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "Invalid authorization code",
        );
    }
    match (&claims.code_challenge, &claims.code_challenge_method) {
        (Some(challenge), Some(method)) if method == "S256" => {
            let Some(verifier) = form.code_verifier.as_deref() else {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "code_verifier is required",
                );
            };
            if !crate::authority::oauth::pkce_shapes_ok(challenge, Some("S256"))
                || !crate::authority::oauth::pkce_verify(verifier, challenge)
            {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "PKCE verification failed",
                );
            }
        }
        (None, None) => {
            if client.public {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "PKCE verification failed",
                );
            }
        }
        _ => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "PKCE verification failed",
            );
        }
    }
    let user = match store::get_user_conn(&mut tx, &claims.user_id).await {
        Ok(Some(user)) if !user.disabled => user,
        Ok(_) => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "User is not active",
            )
        }
        Err(_) => {
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    };
    match store::client_allows_user_conn(&mut tx, client, &user.id).await {
        Ok(true) => {}
        Ok(false) => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "User is not allowed to use this application",
            );
        }
        Err(_) => {
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    }
    let tokens = match mint_tokens_for(
        state,
        &mut tx,
        signing_key,
        client,
        &user,
        &claims.scopes,
        claims.nonce.as_deref(),
        claims.auth_time,
        None,
    )
    .await
    {
        Ok(tokens) => tokens,
        Err(res) => return res,
    };
    if tx.commit().await.is_err() {
        return oauth_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Identity authority unavailable",
        );
    }
    no_store_json(tokens)
}

async fn refresh_token_grant(
    state: &AppState,
    client: &Client,
    form: &TokenForm,
    signing_key: &jwt::ActiveKey,
) -> Response {
    let Some(refresh) = form
        .refresh_token
        .clone()
        .filter(|t| !t.is_empty() && t.len() <= 512)
    else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "refresh_token is required",
        );
    };
    let mut tx = match state.pool.begin_with("BEGIN IMMEDIATE").await {
        Ok(tx) => tx,
        Err(_) => {
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    };
    let record = match store::claim_refresh_token(&mut tx, &refresh, &client.id).await {
        Ok(record) => record,
        Err(store::RefreshError::Reuse) => {
            // Family already revoked by the claim; commit the revocation.
            let _ = tx.commit().await;
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "Refresh token was already used",
            );
        }
        Err(store::RefreshError::Invalid) => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "Invalid or expired refresh token",
            );
        }
    };
    let mut scopes = record.scopes.clone();
    if let Some(requested) = form.scope.as_deref().filter(|s| !s.trim().is_empty()) {
        let wanted = filter_scopes(Some(requested));
        if wanted.is_empty() || wanted.iter().any(|s| !scopes.iter().any(|g| g == s)) {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_scope",
                "Requested scope exceeds the original grant",
            );
        }
        scopes = wanted;
    }
    let user = match store::get_user_conn(&mut tx, &record.user_id).await {
        Ok(Some(user)) if !user.disabled => user,
        Ok(_) => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "User is not active",
            );
        }
        Err(_) => {
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    };
    match store::client_allows_user_conn(&mut tx, client, &user.id).await {
        Ok(true) => {}
        Ok(false) => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "User is not allowed to use this application",
            );
        }
        Err(_) => {
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    }
    let tokens = match mint_tokens_for(
        state,
        &mut tx,
        signing_key,
        client,
        &user,
        &scopes,
        None,
        record.auth_time,
        Some(&record.family_id),
    )
    .await
    {
        Ok(tokens) => tokens,
        Err(res) => return res,
    };
    if tx.commit().await.is_err() {
        return oauth_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "Identity authority unavailable",
        );
    }
    no_store_json(tokens)
}

// ---------------------------------------------------------------------------
// Userinfo
// ---------------------------------------------------------------------------

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
        Some(token.to_string())
    } else {
        None
    }
}

async fn userinfo_response(state: &AppState, token: Option<String>) -> Response {
    let Some(token) = token else {
        let mut res = oauth_error(
            StatusCode::UNAUTHORIZED,
            "invalid_token",
            "Bearer access token required",
        );
        res.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"Noite ID\""),
        );
        return res;
    };
    let access = match store::resolve_access_token(&state.pool, &token).await {
        Ok(Some(access)) => access,
        Ok(None) => {
            let mut res = oauth_error(
                StatusCode::UNAUTHORIZED,
                "invalid_token",
                "The access token is invalid, expired, or revoked",
            );
            res.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer error=\"invalid_token\""),
            );
            return res;
        }
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "identity access token lookup failed"
            );
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    };
    if !access.scopes.iter().any(|s| s == SCOPE_OPENID) {
        return oauth_error(
            StatusCode::FORBIDDEN,
            "insufficient_scope",
            "The openid scope is required",
        );
    }
    let client = match store::get_client(&state.pool, &access.client_id).await {
        Ok(Some(c)) => c,
        _ => {
            return oauth_error(
                StatusCode::UNAUTHORIZED,
                "invalid_token",
                "The access token is invalid, expired, or revoked",
            );
        }
    };
    match store::client_allows_user(&state.pool, &client, &access.user_id).await {
        Ok(true) => {}
        Ok(false) => {
            return oauth_error(
                StatusCode::UNAUTHORIZED,
                "invalid_token",
                "User is not allowed to use this application",
            );
        }
        Err(_) => {
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    }
    let user = match store::get_user(&state.pool, &access.user_id).await {
        Ok(Some(user)) if !user.disabled => user,
        _ => {
            return oauth_error(
                StatusCode::UNAUTHORIZED,
                "invalid_token",
                "The access token is invalid, expired, or revoked",
            );
        }
    };
    let groups = match store::user_group_names(&state.pool, &user.id).await {
        Ok(g) => g,
        Err(_) => {
            return oauth_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                "Identity authority unavailable",
            );
        }
    };
    let mut claims = scoped_claims(&user, &access.scopes, &groups);
    claims.insert("sub".into(), json!(user.id));
    no_store_json(Value::Object(claims))
}

async fn userinfo_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    userinfo_response(&state, bearer_token(&headers)).await
}

async fn userinfo_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<TokenForm>,
) -> Response {
    let token = bearer_token(&headers).or(form.access_token.filter(|t| !t.is_empty()));
    userinfo_response(&state, token).await
}

// ---------------------------------------------------------------------------
// End session
// ---------------------------------------------------------------------------

async fn logout_redirect_target(
    state: &AppState,
    params: &HashMap<String, String>,
) -> Option<String> {
    let post_logout = params
        .get("post_logout_redirect_uri")
        .filter(|s| !s.is_empty() && s.len() <= 2048)?
        .clone();
    let client_id = match param(params, "client_id") {
        Some(id) => Some(id),
        None => match param(params, "id_token_hint") {
            Some(hint) => match jwt::jwks(&state.pool).await {
                Ok(jwks) => jwt::verify_jwt(&jwks, &hint).ok().and_then(|payload| {
                    payload.get("aud").and_then(|a| match a {
                        Value::String(s) => Some(s.clone()),
                        Value::Array(items) => {
                            items.first().and_then(|v| v.as_str()).map(str::to_string)
                        }
                        _ => None,
                    })
                }),
                Err(_) => None,
            },
            None => None,
        },
    }?;
    let client = store::get_client(&state.pool, &client_id).await.ok()??;
    if !redirect::matches_any(&client.post_logout_redirect_uris, &post_logout) {
        return None;
    }
    if let Some(state_val) = param(params, "state") {
        append_query(&post_logout, &[("state", &state_val)])
    } else {
        Some(post_logout)
    }
}

async fn end_session_common(
    state: &AppState,
    headers: HeaderMap,
    params: &HashMap<String, String>,
    is_post: bool,
) -> Response {
    let hint_matches = id_token_hint_matches(
        state,
        &headers,
        params.get("id_token_hint").map(String::as_str),
    )
    .await;
    let confirmed = is_post && params.get("confirm").map(String::as_str) == Some("1");
    if confirmed && !same_origin_or_fetch_site(state, &headers) {
        return oauth_error(
            StatusCode::FORBIDDEN,
            "invalid_request",
            "Logout confirmation requires a same-origin request",
        );
    }
    let target = logout_redirect_target(state, params).await;
    if !hint_matches && !confirmed {
        // Without a matching id_token_hint, logout needs explicit
        // confirmation first: a cross-site link cannot sign the user out.
        let mut fields = String::new();
        for (key, value) in params {
            if matches!(
                key.as_str(),
                "id_token_hint" | "post_logout_redirect_uri" | "state" | "client_id"
            ) {
                fields.push_str(&format!(
                    "<input type=\"hidden\" name=\"{}\" value=\"{}\">",
                    escape_html(key),
                    escape_html(value)
                ));
            }
        }
        let body = format!(
            "<h1>Sign out of Noite ID?</h1>\
             <p>This will end your Noite ID session on this browser.</p>\
             <form method=\"post\" action=\"/end_session\">\
             <input type=\"hidden\" name=\"confirm\" value=\"1\">{fields}\
             <button type=\"submit\">Sign out</button></form>"
        );
        let extra = target
            .as_deref()
            .and_then(super::validated_form_origin)
            .map(|origin| format!(" {origin}"))
            .unwrap_or_default();
        return html_page_with_form_action("Sign out", &body, &extra);
    }
    let mut clear_cookie = None;
    if let Some(token) = identity_cookie(&headers) {
        if let Ok(Some(session)) = store::load_session(&state.pool, &token).await {
            if let Ok(mut conn) = state.pool.acquire().await {
                let _ = store::revoke_session(&mut conn, &session.session_id).await;
            }
        }
        clear_cookie = Some(format!(
            "{}=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
            store::SESSION_COOKIE
        ));
    }
    let mut res = match target {
        Some(loc) => redirect_response(loc),
        None => {
            let origin = identity_origin(state);
            redirect_response(format!("{origin}/?logged_out=1"))
        }
    };
    if let Some(cookie) = clear_cookie {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            res.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    res
}

async fn end_session_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    end_session_common(&state, headers, &params, false).await
}

async fn end_session_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(params): Form<HashMap<String, String>>,
) -> Response {
    end_session_common(&state, headers, &params, true).await
}

#[allow(dead_code)]
fn _unused(_: Arc<()>, _: &Config) {}
