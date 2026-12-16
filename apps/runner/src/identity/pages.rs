//! Hosted pages, passkey ceremonies and browser-facing endpoints on
//! `id.<base>`: edge authorize hand-off, passkey sign-in/sign-up, account
//! management (own passkeys + connected apps), and email recovery codes.

use axum::{
    extract::{OriginalUri, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    Json,
};
use base64::{
    engine::general_purpose::URL_SAFE, engine::general_purpose::URL_SAFE_NO_PAD, Engine as _,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::authority::webauthn::{self, Rp};
use crate::models::now_iso;
use crate::AppState;

use super::store::{self, normalize_binding_host, SessionUser, User};

const CEREMONY_TIMEOUT_MS: u64 = 60_000;
const BODY_MAX: usize = 16 * 1024;

// ---------------------------------------------------------------------------
// Small response helpers
// ---------------------------------------------------------------------------

fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn text_error(status: StatusCode, message: &'static str) -> Response {
    no_store((status, message).into_response())
}

fn json_error(status: StatusCode, error: &'static str, description: &'static str) -> Response {
    no_store(
        (
            status,
            Json(json!({ "error": error, "error_description": description })),
        )
            .into_response(),
    )
}

fn redirect(location: String) -> Response {
    let mut res = (StatusCode::FOUND, "").into_response();
    match HeaderValue::from_str(&location) {
        Ok(value) => {
            res.headers_mut().insert(header::LOCATION, value);
            no_store(res)
        }
        Err(_) => text_error(StatusCode::BAD_REQUEST, "invalid redirect"),
    }
}

fn set_cookie_value(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{}={}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={}",
        store::SESSION_COOKIE,
        token,
        store::SESSION_ABSOLUTE_SECS
    ))
    .expect("session token is base64url")
}

fn clear_cookie_value() -> HeaderValue {
    HeaderValue::from_static(
        "__Host-noite_id_session=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
    )
}

fn with_cookie(mut res: Response, cookie: HeaderValue) -> Response {
    res.headers_mut().append(header::SET_COOKIE, cookie);
    no_store(res)
}

// ---------------------------------------------------------------------------
// Origin / host helpers
// ---------------------------------------------------------------------------

pub(crate) fn identity_origin(state: &AppState) -> String {
    state.config.public_identity_origin()
}

fn rp(state: &AppState) -> Rp {
    Rp {
        rp_id: state.config.base_domain.clone(),
        origin: identity_origin(state),
    }
}

/// Mutating browser endpoints require proof the call came from our own page
/// (exact Origin, or a Referer under the identity origin).
fn same_origin_identity(state: &AppState, headers: &HeaderMap) -> bool {
    let origin = identity_origin(state);
    if let Some(request_origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        return request_origin == origin;
    }
    if let Some(referer) = headers.get(header::REFERER).and_then(|v| v.to_str().ok()) {
        return referer == origin || referer.starts_with(&format!("{origin}/"));
    }
    false
}

pub(crate) fn identity_cookie(headers: &HeaderMap) -> Option<String> {
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    cookie.split(';').find_map(|part| {
        part.trim()
            .strip_prefix(&format!("{}=", store::SESSION_COOKIE))
            .map(|s| s.to_string())
    })
}

#[allow(clippy::result_large_err)]
async fn current_session(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<SessionUser>, Response> {
    let Some(token) = identity_cookie(headers) else {
        return Ok(None);
    };
    match store::load_session(&state.pool, &token).await {
        Ok(session) => Ok(session),
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "identity session lookup failed");
            Err(json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            ))
        }
    }
}

#[allow(clippy::result_large_err)]
async fn require_session(state: &AppState, headers: &HeaderMap) -> Result<SessionUser, Response> {
    match current_session(state, headers).await? {
        Some(session) => Ok(session),
        None => Err(json_error(
            StatusCode::UNAUTHORIZED,
            "no_session",
            "No live session; sign in with your passkey",
        )),
    }
}

// ---------------------------------------------------------------------------
// WebAuthn payload helpers
// ---------------------------------------------------------------------------

fn b64_decode_capped(s: &str, max_chars: usize) -> Result<Vec<u8>, ()> {
    if s.len() > max_chars || s.is_empty() {
        return Err(());
    }
    URL_SAFE_NO_PAD
        .decode(s)
        .or_else(|_| URL_SAFE.decode(s))
        .map_err(|_| ())
}

fn cred_id_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 2048
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'=')
}

fn user_id_b64(user_id: &str) -> String {
    URL_SAFE_NO_PAD.encode(user_id.as_bytes())
}

struct ParsedRegistration {
    cred_id: String,
    client_data: Vec<u8>,
    attestation_object: Vec<u8>,
    transports: String,
}

fn parse_registration(value: &Value) -> Result<ParsedRegistration, ()> {
    let id = value.get("id").and_then(|v| v.as_str()).ok_or(())?;
    if !cred_id_ok(id) {
        return Err(());
    }
    if value.get("type").and_then(|v| v.as_str()) != Some("public-key") {
        return Err(());
    }
    let response = value.get("response").ok_or(())?;
    let client_data = response
        .get("clientDataJSON")
        .and_then(|v| v.as_str())
        .ok_or(())?;
    let attestation_object = response
        .get("attestationObject")
        .and_then(|v| v.as_str())
        .ok_or(())?;
    let transports = match response.get("transports") {
        None => "[]".to_string(),
        Some(list) => {
            let names = list.as_array().ok_or(())?;
            for name in names {
                match name.as_str() {
                    Some("usb" | "nfc" | "ble" | "hybrid" | "internal") => {}
                    _ => return Err(()),
                }
            }
            serde_json::to_string(names).map_err(|_| ())?
        }
    };
    Ok(ParsedRegistration {
        cred_id: id.to_string(),
        client_data: b64_decode_capped(client_data, BODY_MAX)?,
        attestation_object: b64_decode_capped(attestation_object, BODY_MAX)?,
        transports,
    })
}

struct ParsedAssertion {
    cred_id: String,
    client_data: Vec<u8>,
    authenticator_data: Vec<u8>,
    signature: Vec<u8>,
    user_handle: Option<Vec<u8>>,
}

fn parse_assertion(value: &Value) -> Result<ParsedAssertion, ()> {
    let id = value.get("id").and_then(|v| v.as_str()).ok_or(())?;
    if !cred_id_ok(id) {
        return Err(());
    }
    if value.get("type").and_then(|v| v.as_str()) != Some("public-key") {
        return Err(());
    }
    let response = value.get("response").ok_or(())?;
    let get = |name: &str| {
        response
            .get(name)
            .and_then(|v| v.as_str())
            .ok_or(())
            .and_then(|s| b64_decode_capped(s, BODY_MAX))
    };
    let user_handle = response
        .get("userHandle")
        .and_then(|v| v.as_str())
        .map(|h| b64_decode_capped(h, 256))
        .transpose()
        .map_err(|_| ())?;
    Ok(ParsedAssertion {
        cred_id: id.to_string(),
        client_data: get("clientDataJSON")?,
        authenticator_data: get("authenticatorData")?,
        signature: get("signature")?,
        user_handle,
    })
}

fn pub_key_cred_params() -> Value {
    json!([
        {"type": "public-key", "alg": -7},
        {"type": "public-key", "alg": -8},
        {"type": "public-key", "alg": -257},
    ])
}

fn register_public_key(
    rp: &Rp,
    challenge_b64: &str,
    user_id: &str,
    user_name: &str,
    exclude: Vec<Value>,
) -> Value {
    json!({
        "rp": {"id": rp.rp_id, "name": "Noite ID"},
        "user": {"id": user_id, "name": user_name, "displayName": user_name},
        "challenge": challenge_b64,
        "pubKeyCredParams": pub_key_cred_params(),
        "excludeCredentials": exclude,
        "authenticatorSelection": {
            "residentKey": "preferred",
            "requireResidentKey": false,
            "userVerification": "required",
        },
        "attestation": "none",
        "timeout": CEREMONY_TIMEOUT_MS,
    })
}

fn user_json(user: &User, groups: &[String]) -> Value {
    json!({
        "id": user.id,
        "email": user.email,
        "email_verified": user.email_verified,
        "name": user.name,
        "preferred_username": user.preferred_username(),
        "groups": groups,
    })
}

// ---------------------------------------------------------------------------
// Pages (HTML + inline nonce scripts)
// ---------------------------------------------------------------------------

const CSS: &str = "body{font-family:system-ui,sans-serif;max-width:34rem;margin:4rem auto;padding:0 1rem;line-height:1.5}button{font-size:1rem;padding:.5rem 1rem;cursor:pointer;margin:.25rem}input{font-size:1rem;padding:.4rem;width:100%;box-sizing:border-box;margin:.25rem 0}.err{color:#a00;white-space:pre-wrap}ul{padding-left:1.2rem}li{margin:.4rem 0}.meta{color:#555;font-size:.85rem}";
const HELPERS: &str = "const $=id=>document.getElementById(id);const err=m=>{const e=$('err');if(e)e.textContent=m||''};const b64enc=b=>btoa(String.fromCharCode(...new Uint8Array(b))).replace(/\\+/g,'-').split('/').join('_').replace(/=+$/,'');const b64dec=s=>{s=s.replace(/-/g,'+').replace(/_/g,'/');while(s.length%4)s+='=';const bin=atob(s);const b=new Uint8Array(bin.length);for(let i=0;i<bin.length;i++)b[i]=bin.charCodeAt(i);return b.buffer;};async function postJSON(path,body){const r=await fetch(path,{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify(body)});const j=await r.json();if(!r.ok)throw new Error(j.error_description||j.error||('HTTP '+r.status));return j;}function safeNext(n){n=n||new URLSearchParams(location.search).get('next')||'/account';return (n.startsWith('/')&&!n.startsWith('//'))?n:'/account';}function go(n){location.href=safeNext(n);}";

fn page(title: &str, heading: &str, body: &str, script: &str) -> Response {
    let nonce = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 16]>());
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{title} · Noite ID</title>\
         <style nonce=\"{nonce}\">{css}</style></head>\
         <body><main><h1>{heading}</h1>{body}<p id=\"err\" class=\"err\"></p></main>\
         <script nonce=\"{nonce}\" type=\"module\">{helpers}{script}</script></body></html>",
        css = CSS,
        helpers = HELPERS,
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
                    "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; \
                     img-src 'none'; font-src 'none'; connect-src 'self'; \
                     frame-ancestors 'none'; base-uri 'none'; form-action 'self'"
                ),
            ),
        ],
        Html(html),
    )
        .into_response()
}

const SIGNIN_JS: &str = "const cfg=await (await fetch('/identity/config')).json();if(cfg.email_login)$('email-box').hidden=false;$('login').addEventListener('click',async()=>{err('');try{const o=await postJSON('/identity/login/options',{});const pk=o.publicKey;pk.challenge=b64dec(pk.challenge);pk.allowCredentials=(pk.allowCredentials||[]).map(c=>({...c,id:b64dec(c.id)}));const cred=await navigator.credentials.get({publicKey:pk});const r=cred.response;const body={challenge_id:o.challenge_id,credential:{id:cred.id,type:cred.type,response:{clientDataJSON:b64enc(r.clientDataJSON),authenticatorData:b64enc(r.authenticatorData),signature:b64enc(r.signature)}}};if(r.userHandle)body.credential.response.userHandle=b64enc(r.userHandle);await postJSON('/identity/login/complete',body);go();}catch(e){err(e.message)}});$('email-request').addEventListener('click',async()=>{err('');try{await postJSON('/identity/email/request',{email:$('email-input').value});err('If that account exists, a code is on its way.');}catch(e){err(e.message)}});$('email-complete').addEventListener('click',async()=>{err('');try{await postJSON('/identity/email/complete',{email:$('email-input').value,code:$('code-input').value});go();}catch(e){err(e.message)}});";

const SIGNUP_JS: &str = "const invite=location.hash.slice(1)||new URLSearchParams(location.search).get('invite')||'';const cfg=await (await fetch('/identity/config')).json();if(!invite&&!cfg.signup_open){err('Sign-up is closed. Ask an administrator for an invitation link.');$('signup').disabled=true;}if(invite){$('invite').textContent='You are accepting an invitation.';}$('signup').addEventListener('click',async()=>{err('');try{const email=$('email').value,name=$('name').value,username=$('username').value;const o=await postJSON('/identity/register/options',{invite_token:invite,email,name,username});const pk=o.publicKey;pk.challenge=b64dec(pk.challenge);pk.user.id=b64dec(pk.user.id);pk.excludeCredentials=(pk.excludeCredentials||[]).map(c=>({...c,id:b64dec(c.id)}));const cred=await navigator.credentials.create({publicKey:pk});const r=cred.response;await postJSON('/identity/register/complete',{challenge_id:o.challenge_id,invite_token:invite,email,name,username,credential:{id:cred.id,type:cred.type,response:{clientDataJSON:b64enc(r.clientDataJSON),attestationObject:b64enc(r.attestationObject),transports:r.getTransports?r.getTransports():[]}}});go();}catch(e){err(e.message)}});";

const ACCOUNT_JS: &str = "const me=await (await fetch('/identity/me')).json();if(!me.user){location.href='/signin?next='+encodeURIComponent('/account');}else{$('who').textContent=(me.user.name||me.user.preferred_username||me.user.email||me.user.id);$('meta').textContent=[me.user.email,me.user.preferred_username].filter(Boolean).join(' · ');$('groups').textContent=(me.user.groups||[]).join(', ')||'(none)';const apps=$('apps');(me.apps||[]).forEach(a=>{const li=document.createElement('li');li.textContent=a.name+' — '+a.scopes.join(' ');const b=document.createElement('button');b.textContent='Disconnect';b.addEventListener('click',async()=>{b.disabled=true;try{await postJSON('/identity/apps/'+encodeURIComponent(a.client_id)+'/disconnect',{});renderApps();}catch(e){err(e.message);b.disabled=false}});li.appendChild(b);apps.appendChild(li);});if(!(me.apps||[]).length)apps.appendChild(document.createElement('li')).textContent='No connected apps.';async function loadPasskeys(){const list=await (await fetch('/identity/passkeys')).json();const ul=$('passkeys');ul.textContent='';(list.passkeys||[]).forEach(k=>{const li=document.createElement('li');li.textContent=(k.label||'Passkey '+k.id.slice(0,10))+' — created '+k.created_at+(k.last_used_at?' — last used '+k.last_used_at:'');const b=document.createElement('button');b.textContent='Remove';b.addEventListener('click',async()=>{if(!confirm('Remove this passkey?'))return;const r=await fetch('/identity/passkeys/'+encodeURIComponent(k.id),{method:'DELETE'});if(!r.ok){err('Could not remove');return;}loadPasskeys();});li.appendChild(b);ul.appendChild(li);});if(!(list.passkeys||[]).length)ul.appendChild(document.createElement('li')).textContent='No passkeys yet.';}$('add-passkey').addEventListener('click',async()=>{err('');try{const o=await postJSON('/identity/passkeys/options',{});const pk=o.publicKey;pk.challenge=b64dec(pk.challenge);pk.user.id=b64dec(pk.user.id);pk.excludeCredentials=(pk.excludeCredentials||[]).map(c=>({...c,id:b64dec(c.id)}));const cred=await navigator.credentials.create({publicKey:pk});const r=cred.response;await postJSON('/identity/passkeys/complete',{challenge_id:o.challenge_id,credential:{id:cred.id,type:cred.type,response:{clientDataJSON:b64enc(r.clientDataJSON),attestationObject:b64enc(r.attestationObject),transports:r.getTransports?r.getTransports():[]}}});loadPasskeys();}catch(e){err(e.message)}});$('logout').addEventListener('click',async()=>{try{await postJSON('/identity/logout',{});}catch(e){}location.href='/signin';});function renderApps(){fetch('/identity/me').then(r=>r.json()).then(m=>{const a=$('apps');a.textContent='';(m.apps||[]).forEach(x=>{const li=document.createElement('li');li.textContent=x.name+' — '+x.scopes.join(' ');a.appendChild(li);});if(!(m.apps||[]).length)a.appendChild(document.createElement('li')).textContent='No connected apps.';});}loadPasskeys();}";

async fn signin_page() -> Response {
    page(
        "Sign in",
        "Sign in to Noite ID",
        "<p>Use a passkey on this device, or get a one-time code by email.</p>\
         <button id=\"login\">Sign in with passkey</button>\
         <div id=\"email-box\" hidden><hr><p>Email sign-in code</p>\
         <input id=\"email-input\" type=\"email\" autocomplete=\"email\" placeholder=\"you@example.com\">\
         <button id=\"email-request\">Send code</button>\
         <input id=\"code-input\" inputmode=\"numeric\" autocomplete=\"one-time-code\" placeholder=\"6-digit code\">\
         <button id=\"email-complete\">Sign in with code</button></div>\
         <p class=\"meta\">New here? <a href=\"/signup\">Create an account</a></p>",
        SIGNIN_JS,
    )
}

async fn signup_page() -> Response {
    page(
        "Sign up",
        "Create your Noite ID",
        "<p id=\"invite\">Sign up with a passkey.</p>\
         <input id=\"email\" type=\"email\" autocomplete=\"email\" placeholder=\"you@example.com\">\
         <input id=\"name\" autocomplete=\"name\" placeholder=\"Full name\">\
         <input id=\"username\" autocomplete=\"username\" placeholder=\"Username (optional)\">\
         <button id=\"signup\">Create passkey</button>\
         <p class=\"meta\">Already have an account? <a href=\"/signin\">Sign in</a></p>",
        SIGNUP_JS,
    )
}

async fn account_page() -> Response {
    page(
        "Account",
        "Your Noite ID account",
        "<p id=\"who\">Checking your session…</p><p id=\"meta\" class=\"meta\"></p>\
         <p>Groups: <span id=\"groups\"></span></p>\
         <h2>Passkeys</h2><ul id=\"passkeys\"></ul>\
         <button id=\"add-passkey\">Add passkey</button>\
         <h2>Connected apps</h2><ul id=\"apps\"></ul>\
         <button id=\"logout\">Sign out</button>",
        ACCOUNT_JS,
    )
}

pub(super) async fn home(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match current_session(&state, &headers).await {
        Ok(Some(_)) => redirect("/account".to_string()),
        _ => redirect("/signin".to_string()),
    }
}

pub(super) async fn signin() -> Response {
    signin_page().await
}

pub(super) async fn signup() -> Response {
    signup_page().await
}

pub(super) async fn account() -> Response {
    account_page().await
}

/// `GET /logout`: revoke the identity session and land on the sign-in page.
pub(super) async fn logout_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(token) = identity_cookie(&headers) {
        if let Ok(Some(session)) = store::load_session(&state.pool, &token).await {
            if let Ok(mut conn) = state.pool.acquire().await {
                let _ = store::revoke_session(&mut conn, &session.session_id).await;
            }
        }
    }
    with_cookie(redirect("/signin".to_string()), clear_cookie_value())
}

pub(super) async fn config_info(State(state): State<AppState>) -> Response {
    let open = store::signup_open(&state.pool).await.unwrap_or(false);
    no_store(
        Json(json!({
            "signup_open": open,
            "email_login": super::email::email_login_enabled(),
        }))
        .into_response(),
    )
}

// ---------------------------------------------------------------------------
// Passkey login
// ---------------------------------------------------------------------------

pub(super) async fn login_options(State(state): State<AppState>) -> Response {
    let rp = rp(&state);
    let (challenge_id, challenge) = match store::create_challenge(
        &state.pool,
        store::ChallengeKind::Login,
        None,
        None,
        &rp.rp_id,
        &rp.origin,
    )
    .await
    {
        Ok(pair) => pair,
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "identity login options failed");
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    no_store(
        Json(json!({
            "challenge_id": challenge_id,
            "publicKey": {
                "rpId": rp.rp_id,
                "challenge": challenge,
                "timeout": CEREMONY_TIMEOUT_MS,
                "userVerification": "required",
                "allowCredentials": [],
            },
        }))
        .into_response(),
    )
}

pub(super) async fn login_complete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !same_origin_identity(&state, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
        );
    }
    let Some(challenge_id) = body
        .get("challenge_id")
        .and_then(|v| v.as_str())
        .filter(|c| !c.is_empty() && c.len() <= 128)
        .map(|s| s.to_string())
    else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
        );
    };
    let Some(credential) = body.get("credential") else {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "Sign-in failed",
        );
    };
    let assertion = match parse_assertion(credential) {
        Ok(a) => a,
        Err(()) => {
            return json_error(
                StatusCode::UNAUTHORIZED,
                "invalid_credentials",
                "Sign-in failed",
            );
        }
    };
    match store::peek_challenge(&state.pool, &challenge_id).await {
        Ok(Some((store::ChallengeKind::Login, None))) => {}
        Ok(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_ceremony",
                "This ceremony is unknown, expired, or already completed; start again",
            );
        }
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "identity login lookup failed");
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    }
    let stored = match store::credential_for_auth(&state.pool, &assertion.cred_id).await {
        Ok(Some(s)) if !s.disabled => s,
        Ok(_) => {
            return json_error(
                StatusCode::UNAUTHORIZED,
                "invalid_credentials",
                "Sign-in failed",
            );
        }
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "identity credential lookup failed"
            );
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    let mut tx = match state.pool.begin_with("BEGIN IMMEDIATE").await {
        Ok(tx) => tx,
        Err(_) => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    let ceremony = match store::consume_challenge(&mut tx, &challenge_id).await {
        Ok(c) => c,
        Err(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_ceremony",
                "This ceremony is unknown, expired, or already completed; start again",
            );
        }
    };
    let rp = rp(&state);
    if ceremony.kind != store::ChallengeKind::Login
        || ceremony.rp_id != rp.rp_id
        || ceremony.origin != rp.origin
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
        );
    }
    // Re-read counter and standing inside the transaction.
    let fresh: Option<(i64, Option<String>)> = sqlx::query_as(
        "SELECT p.sign_count, u.disabled_at FROM identity_passkey p JOIN identity_user u ON u.id = p.user_id \
         WHERE p.cred_id = ? AND p.user_id = ?",
    )
    .bind(&assertion.cred_id)
    .bind(&stored.user_id)
    .fetch_optional(&mut *tx)
    .await
    .ok()
    .flatten();
    let Some((stored_count, disabled_at)) = fresh else {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "Sign-in failed",
        );
    };
    if disabled_at.is_some() {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "Sign-in failed",
        );
    }
    if let Some(handle) = &assertion.user_handle {
        if handle.as_slice() != stored.user_id.as_bytes() {
            return json_error(
                StatusCode::UNAUTHORIZED,
                "invalid_credentials",
                "Sign-in failed",
            );
        }
    }
    let key = webauthn::StoredKey {
        alg: stored.alg,
        cose_key: stored.cose_key.clone(),
    };
    let new_count = match webauthn::verify_assertion(
        &rp,
        &key,
        stored_count.max(0) as u32,
        &ceremony.challenge,
        &assertion.client_data,
        &assertion.authenticator_data,
        &assertion.signature,
    ) {
        Ok(count) => count,
        Err(_) => {
            return json_error(
                StatusCode::UNAUTHORIZED,
                "invalid_credentials",
                "Sign-in failed",
            );
        }
    };
    if let Err(e) = store::record_assertion(&mut tx, &assertion.cred_id, new_count).await {
        tracing::error!(error = format!("{e:#}"), "identity assertion record failed");
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authority_unavailable",
            "Identity authority unavailable",
        );
    }
    let (_, token) = match store::create_session(&mut tx, &stored.user_id).await {
        Ok(pair) => pair,
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "identity session create failed");
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    if tx.commit().await.is_err() {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authority_unavailable",
            "Identity authority unavailable",
        );
    }
    let user = store::get_user(&state.pool, &stored.user_id)
        .await
        .ok()
        .flatten();
    let groups = store::user_group_names(&state.pool, &stored.user_id)
        .await
        .unwrap_or_default();
    let body = match user {
        Some(user) => json!({ "user": user_json(&user, &groups) }),
        None => json!({ "user": { "id": stored.user_id } }),
    };
    with_cookie(
        no_store(Json(body).into_response()),
        set_cookie_value(&token),
    )
}

// ---------------------------------------------------------------------------
// Registration / sign-up
// ---------------------------------------------------------------------------

pub(super) async fn register_options(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !same_origin_identity(&state, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
        );
    }
    let invite_token = body
        .get("invite_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let (email, name, token_digest) = match &invite_token {
        Some(token) => match store::peek_invitation(&state.pool, token).await {
            Ok(Some(inv)) => (inv.email, inv.name, Some(store::digest(token))),
            Ok(None) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_token",
                    "This invitation is invalid, expired, or already used",
                );
            }
            Err(e) => {
                tracing::error!(
                    error = format!("{e:#}"),
                    "identity invitation lookup failed"
                );
                return json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "authority_unavailable",
                    "Identity authority unavailable",
                );
            }
        },
        None => match store::signup_open(&state.pool).await {
            Ok(true) => (String::new(), String::new(), None),
            Ok(false) => {
                return json_error(
                    StatusCode::FORBIDDEN,
                    "signup_closed",
                    "Sign-up is closed; an administrator must invite you",
                );
            }
            Err(_) => {
                return json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "authority_unavailable",
                    "Identity authority unavailable",
                );
            }
        },
    };
    let pending_user_id = crate::models::new_id();
    let display = if !name.is_empty() {
        name
    } else if let Some(e) = body
        .get("email")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        e.to_string()
    } else if !email.is_empty() {
        email
    } else {
        "Noite ID user".to_string()
    };
    let rp = rp(&state);
    let (challenge_id, challenge) = match store::create_challenge(
        &state.pool,
        store::ChallengeKind::Register,
        Some(&pending_user_id),
        token_digest.as_deref(),
        &rp.rp_id,
        &rp.origin,
    )
    .await
    {
        Ok(pair) => pair,
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "identity register options failed");
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    no_store(
        Json(json!({
            "challenge_id": challenge_id,
            "publicKey": register_public_key(
                &rp,
                &challenge,
                &user_id_b64(&pending_user_id),
                &display,
                Vec::new(),
            ),
        }))
        .into_response(),
    )
}

fn validate_email(email: &str) -> bool {
    email.is_empty()
        || (!email.contains([' ', '\r', '\n', '<', '>'])
            && email
                .split_once('@')
                .is_some_and(|(l, d)| !l.is_empty() && d.contains('.')))
}

pub(super) async fn register_complete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !same_origin_identity(&state, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
        );
    }
    let Some(challenge_id) = body
        .get("challenge_id")
        .and_then(|v| v.as_str())
        .filter(|c| !c.is_empty() && c.len() <= 128)
        .map(|s| s.to_string())
    else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
        );
    };
    let Some(credential) = body.get("credential") else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "verification_failed",
            "The passkey ceremony failed verification",
        );
    };
    let reg = match parse_registration(credential) {
        Ok(r) => r,
        Err(()) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "verification_failed",
                "The passkey ceremony failed verification",
            );
        }
    };
    let mut tx = match state.pool.begin_with("BEGIN IMMEDIATE").await {
        Ok(tx) => tx,
        Err(_) => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    let ceremony = match store::consume_challenge(&mut tx, &challenge_id).await {
        Ok(c) => c,
        Err(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_ceremony",
                "This ceremony is unknown, expired, or already completed; start again",
            );
        }
    };
    let rp = rp(&state);
    if ceremony.kind != store::ChallengeKind::Register
        || ceremony.rp_id != rp.rp_id
        || ceremony.origin != rp.origin
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
        );
    }
    let Some(pending_user_id) = ceremony.user_id.clone() else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
        );
    };
    let mut invite_groups: Vec<String> = Vec::new();
    let mut email = body
        .get("email")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    let mut name = body
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    let username = body
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    match &ceremony.token_digest {
        Some(expected_digest) => {
            let Some(token) = body
                .get("invite_token")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_token",
                    "This invitation is invalid, expired, or already used",
                );
            };
            if &store::digest(token) != expected_digest {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_token",
                    "This invitation is invalid, expired, or already used",
                );
            }
            let inv = match store::consume_invitation(&mut tx, token).await {
                Ok(Some(inv)) => inv,
                Ok(None) => {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_token",
                        "This invitation is invalid, expired, or already used",
                    );
                }
                Err(_) => {
                    return json_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "authority_unavailable",
                        "Identity authority unavailable",
                    );
                }
            };
            if !inv.email.is_empty() {
                email = inv.email;
            }
            if name.is_empty() {
                name = inv.name;
            }
            invite_groups = inv.groups;
        }
        None => {
            let open: Option<(String,)> =
                sqlx::query_as("SELECT value FROM identity_setting WHERE key = 'signup_open'")
                    .fetch_optional(&mut *tx)
                    .await
                    .ok()
                    .flatten();
            if !open.is_some_and(|r| r.0 == "1" || r.0 == "true") {
                return json_error(
                    StatusCode::FORBIDDEN,
                    "signup_closed",
                    "Sign-up is closed; an administrator must invite you",
                );
            }
        }
    }
    if !validate_email(&email) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_email",
            "Email address is malformed",
        );
    }
    if !username.is_empty()
        && (username.len() > 64
            || !username
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.@".contains(&b)))
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_username",
            "Username must be 1-64 chars of letters, digits, - _ . @",
        );
    }
    let verified = match webauthn::verify_registration(
        &rp,
        &ceremony.challenge,
        &reg.client_data,
        &reg.attestation_object,
    ) {
        Ok(v) => v,
        Err(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "verification_failed",
                "The passkey ceremony failed verification",
            );
        }
    };
    let cred_id = URL_SAFE_NO_PAD.encode(&verified.cred_id);
    if cred_id != reg.cred_id {
        return json_error(
            StatusCode::BAD_REQUEST,
            "verification_failed",
            "The passkey ceremony failed verification",
        );
    }
    let mut aaguid_hex = String::with_capacity(32);
    for b in verified.aaguid {
        aaguid_hex.push_str(&format!("{b:02x}"));
    }
    if let Err(e) =
        store::insert_user(&mut *tx, &pending_user_id, &email, false, &username, &name).await
    {
        let msg = e.to_string();
        if msg.contains("UNIQUE") {
            return json_error(
                StatusCode::CONFLICT,
                "account_exists",
                "That email or username is already registered",
            );
        }
        tracing::error!(error = format!("{e:#}"), "identity user insert failed");
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authority_unavailable",
            "Identity authority unavailable",
        );
    }
    if let Err(e) = store::register_passkey(
        &mut tx,
        &pending_user_id,
        &cred_id,
        verified.alg,
        &verified.cose_key,
        verified.sign_count,
        &reg.transports,
        &aaguid_hex,
        "",
    )
    .await
    {
        tracing::error!(error = format!("{e:#}"), "identity passkey insert failed");
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authority_unavailable",
            "Identity authority unavailable",
        );
    }
    for group_id in &invite_groups {
        let _ = sqlx::query(
            "INSERT OR IGNORE INTO identity_group_member (group_id, user_id, created_at) \
             SELECT id, ?, ? FROM identity_group WHERE id = ?",
        )
        .bind(&pending_user_id)
        .bind(now_iso())
        .bind(group_id)
        .execute(&mut *tx)
        .await;
    }
    let (_, token) = match store::create_session(&mut tx, &pending_user_id).await {
        Ok(pair) => pair,
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "identity session create failed");
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    if tx.commit().await.is_err() {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authority_unavailable",
            "Identity authority unavailable",
        );
    }
    let user = store::get_user(&state.pool, &pending_user_id)
        .await
        .ok()
        .flatten();
    let groups = store::user_group_names(&state.pool, &pending_user_id)
        .await
        .unwrap_or_default();
    let body = match user {
        Some(user) => json!({ "user": user_json(&user, &groups) }),
        None => json!({ "user": { "id": pending_user_id } }),
    };
    with_cookie(
        no_store(Json(body).into_response()),
        set_cookie_value(&token),
    )
}

// ---------------------------------------------------------------------------
// Email login codes
// ---------------------------------------------------------------------------

pub(super) async fn email_request(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !same_origin_identity(&state, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
        );
    }
    if !super::email::email_login_enabled() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "email_not_configured",
            "Email sign-in is not configured on this instance",
        );
    }
    let email = body
        .get("email")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if validate_email(&email) && !email.is_empty() {
        if let Ok(Some(user)) = store::get_user_by_email(&state.pool, &email).await {
            if !user.disabled && !user.email.is_empty() {
                match store::issue_email_code(&state.pool, &user.id).await {
                    Ok(code) => {
                        if let Err(e) = super::email::send_login_code(&user.email, &code).await {
                            tracing::warn!(error = %e, "identity login code email failed");
                        }
                    }
                    Err(e) => {
                        tracing::error!(
                            error = format!("{e:#}"),
                            "identity email code issue failed"
                        );
                    }
                }
            }
        }
    }
    no_store(Json(json!({ "ok": true })).into_response())
}

pub(super) async fn email_complete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !same_origin_identity(&state, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
        );
    }
    let email = body
        .get("email")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    let code = body
        .get("code")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if email.is_empty() || code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
            "Email sign-in failed",
        );
    }
    let user = match store::get_user_by_email(&state.pool, &email).await {
        Ok(Some(user)) if !user.disabled => user,
        _ => {
            return json_error(
                StatusCode::UNAUTHORIZED,
                "invalid_credentials",
                "Email sign-in failed",
            );
        }
    };
    let mut tx = match state.pool.begin_with("BEGIN IMMEDIATE").await {
        Ok(tx) => tx,
        Err(_) => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    match store::consume_email_code(&mut tx, &user.id, &code).await {
        Ok(true) => {}
        Ok(false) => {
            return json_error(
                StatusCode::UNAUTHORIZED,
                "invalid_credentials",
                "Email sign-in failed",
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    }
    let (_, token) = match store::create_session(&mut tx, &user.id).await {
        Ok(pair) => pair,
        Err(_) => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    if tx.commit().await.is_err() {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authority_unavailable",
            "Identity authority unavailable",
        );
    }
    let groups = store::user_group_names(&state.pool, &user.id)
        .await
        .unwrap_or_default();
    with_cookie(
        no_store(Json(json!({ "user": user_json(&user, &groups) })).into_response()),
        set_cookie_value(&token),
    )
}

// ---------------------------------------------------------------------------
// Account session endpoints
// ---------------------------------------------------------------------------

pub(super) async fn me(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let session = match require_session(&state, &headers).await {
        Ok(s) => s,
        Err(res) => return res,
    };
    let groups = store::user_group_names(&state.pool, &session.user.id)
        .await
        .unwrap_or_default();
    let apps = store::connected_apps(&state.pool, &session.user.id)
        .await
        .map(|apps| {
            apps.into_iter()
                .map(|a| {
                    json!({
                        "client_id": a.client_id,
                        "name": a.name,
                        "scopes": a.scopes,
                        "granted_at": a.granted_at,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    no_store(
        Json(json!({
            "user": user_json(&session.user, &groups),
            "apps": apps,
        }))
        .into_response(),
    )
}

pub(super) async fn list_own_passkeys(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let session = match require_session(&state, &headers).await {
        Ok(s) => s,
        Err(res) => return res,
    };
    match store::list_passkeys(&state.pool, &session.user.id).await {
        Ok(list) => {
            let passkeys: Vec<Value> = list
                .into_iter()
                .map(|k| {
                    json!({
                        "id": k.cred_id,
                        "label": k.label,
                        "alg": k.alg,
                        "created_at": k.created_at,
                        "last_used_at": k.last_used_at,
                    })
                })
                .collect();
            no_store(Json(json!({ "passkeys": passkeys })).into_response())
        }
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "identity passkeys list failed");
            json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            )
        }
    }
}

pub(super) async fn delete_own_passkey(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(cred_id): Path<String>,
) -> Response {
    let session = match require_session(&state, &headers).await {
        Ok(s) => s,
        Err(res) => return res,
    };
    match store::remove_passkey(&state.pool, &session.user.id, &cred_id).await {
        Ok(true) => no_store(Json(json!({ "ok": true })).into_response()),
        Ok(false) => json_error(StatusCode::NOT_FOUND, "not_found", "Passkey not found"),
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "identity passkey remove failed");
            json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            )
        }
    }
}

pub(super) async fn passkeys_options(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if !same_origin_identity(&state, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
        );
    }
    let session = match require_session(&state, &headers).await {
        Ok(s) => s,
        Err(res) => return res,
    };
    let exclude = store::list_passkeys(&state.pool, &session.user.id)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|k| json!({ "type": "public-key", "id": k.cred_id }))
        .collect();
    let rp = rp(&state);
    let (challenge_id, challenge) = match store::create_challenge(
        &state.pool,
        store::ChallengeKind::AddPasskey,
        Some(&session.user.id),
        None,
        &rp.rp_id,
        &rp.origin,
    )
    .await
    {
        Ok(pair) => pair,
        Err(_) => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    let display = if session.user.name.is_empty() {
        session.user.preferred_username()
    } else {
        session.user.name.clone()
    };
    no_store(
        Json(json!({
            "challenge_id": challenge_id,
            "publicKey": register_public_key(
                &rp,
                &challenge,
                &user_id_b64(&session.user.id),
                &display,
                exclude,
            ),
        }))
        .into_response(),
    )
}

pub(super) async fn passkeys_complete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !same_origin_identity(&state, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
        );
    }
    let session = match require_session(&state, &headers).await {
        Ok(s) => s,
        Err(res) => return res,
    };
    let Some(challenge_id) = body
        .get("challenge_id")
        .and_then(|v| v.as_str())
        .filter(|c| !c.is_empty() && c.len() <= 128)
        .map(|s| s.to_string())
    else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
        );
    };
    let Some(credential) = body.get("credential") else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "verification_failed",
            "The passkey ceremony failed verification",
        );
    };
    let reg = match parse_registration(credential) {
        Ok(r) => r,
        Err(()) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "verification_failed",
                "The passkey ceremony failed verification",
            );
        }
    };
    let mut tx = match state.pool.begin_with("BEGIN IMMEDIATE").await {
        Ok(tx) => tx,
        Err(_) => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    let ceremony = match store::consume_challenge(&mut tx, &challenge_id).await {
        Ok(c) => c,
        Err(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_ceremony",
                "This ceremony is unknown, expired, or already completed; start again",
            );
        }
    };
    let rp = rp(&state);
    if ceremony.kind != store::ChallengeKind::AddPasskey
        || ceremony.user_id.as_deref() != Some(session.user.id.as_str())
        || ceremony.rp_id != rp.rp_id
        || ceremony.origin != rp.origin
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_ceremony",
            "This ceremony is unknown, expired, or already completed; start again",
        );
    }
    let verified = match webauthn::verify_registration(
        &rp,
        &ceremony.challenge,
        &reg.client_data,
        &reg.attestation_object,
    ) {
        Ok(v) => v,
        Err(_) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "verification_failed",
                "The passkey ceremony failed verification",
            );
        }
    };
    let cred_id = URL_SAFE_NO_PAD.encode(&verified.cred_id);
    if cred_id != reg.cred_id {
        return json_error(
            StatusCode::BAD_REQUEST,
            "verification_failed",
            "The passkey ceremony failed verification",
        );
    }
    let mut aaguid_hex = String::with_capacity(32);
    for b in verified.aaguid {
        aaguid_hex.push_str(&format!("{b:02x}"));
    }
    if store::register_passkey(
        &mut tx,
        &session.user.id,
        &cred_id,
        verified.alg,
        &verified.cose_key,
        verified.sign_count,
        &reg.transports,
        &aaguid_hex,
        "",
    )
    .await
    .is_err()
    {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authority_unavailable",
            "Identity authority unavailable",
        );
    }
    if tx.commit().await.is_err() {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authority_unavailable",
            "Identity authority unavailable",
        );
    }
    list_own_passkeys(State(state), headers).await
}

pub(super) async fn logout_post(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let session = match require_session(&state, &headers).await {
        Ok(s) => s,
        Err(res) => return res,
    };
    if let Ok(mut conn) = state.pool.acquire().await {
        let _ = store::revoke_session(&mut conn, &session.session_id).await;
    }
    with_cookie(
        no_store(Json(json!({ "ok": true })).into_response()),
        clear_cookie_value(),
    )
}

pub(super) async fn disconnect_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(client_id): Path<String>,
) -> Response {
    if !same_origin_identity(&state, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
        );
    }
    let session = match require_session(&state, &headers).await {
        Ok(s) => s,
        Err(res) => return res,
    };
    match store::disconnect_app(&state.pool, &session.user.id, &client_id).await {
        Ok(_) => no_store(Json(json!({ "ok": true })).into_response()),
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "identity disconnect failed");
            json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Edge authorize (IdentityEdge contract)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub(crate) struct EdgeAuthorizeQuery {
    project: Option<String>,
    return_to: Option<String>,
    state: Option<String>,
}

fn next_path(uri: &axum::http::Uri) -> String {
    uri.path_and_query()
        .map(|p| p.as_str().to_string())
        .filter(|p| p.starts_with('/'))
        .unwrap_or_else(|| "/".to_string())
}

/// Whether `host` is a host the app is served on: its tenant slug host
/// under any base, or a verified custom domain.
pub(crate) async fn app_serves_host(
    pool: &sqlx::SqlitePool,
    cfg: &crate::config::Config,
    app: &crate::models::App,
    host: &str,
) -> Result<bool, sqlx::Error> {
    let host = normalize_binding_host(host);
    if cfg
        .tenant_bases()
        .iter()
        .any(|base| format!("{}.{}", app.slug, base).eq_ignore_ascii_case(&host))
    {
        return Ok(true);
    }
    let row: Option<(i64,)> = sqlx::query_as(
        "SELECT 1 FROM app_domain WHERE app_id = ? AND lower(hostname) = ? AND status = 'verified'",
    )
    .bind(&app.id)
    .bind(&host)
    .fetch_optional(pool)
    .await?;
    Ok(row.is_some())
}

pub(super) async fn edge_authorize(
    State(state): State<AppState>,
    Query(q): Query<EdgeAuthorizeQuery>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let Some(project_id) = q.project.filter(|s| !s.is_empty() && s.len() <= 128) else {
        return text_error(StatusCode::BAD_REQUEST, "project is required");
    };
    let Some(state_param) = q.state.filter(|s| !s.is_empty() && s.len() <= 512) else {
        return text_error(StatusCode::BAD_REQUEST, "state is required");
    };
    let Some(return_to) = q.return_to.filter(|s| !s.is_empty() && s.len() <= 2048) else {
        return text_error(StatusCode::BAD_REQUEST, "return_to is required");
    };
    let Ok(mut url) = reqwest::Url::parse(&return_to) else {
        return text_error(StatusCode::BAD_REQUEST, "return_to must be an absolute URL");
    };
    let localhost = crate::config::is_localhost_domain(&state.config.base_domain);
    let scheme_ok = match url.scheme() {
        "https" => true,
        "http" => localhost,
        _ => false,
    };
    if !scheme_ok
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return text_error(
            StatusCode::BAD_REQUEST,
            "return_to must be an absolute http(s) URL",
        );
    }
    let app = match crate::db::get_app(&state.pool, &project_id).await {
        Ok(Some(app)) => app,
        Ok(None) => return text_error(StatusCode::NOT_FOUND, "project not found"),
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "identity edge authorize app lookup failed"
            );
            return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
        }
    };
    let host = url.host_str().unwrap_or_default().to_string();
    match app_serves_host(&state.pool, &state.config, &app, &host).await {
        Ok(true) => {}
        Ok(false) => {
            return text_error(
                StatusCode::BAD_REQUEST,
                "return_to host does not belong to project",
            );
        }
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "identity edge authorize host lookup failed"
            );
            return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
        }
    }
    let session = match current_session(&state, &headers).await {
        Ok(session) => session,
        Err(_) => return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable"),
    };
    let Some(session) = session else {
        let next = next_path(&uri);
        let Ok(mut target) = reqwest::Url::parse(&identity_origin(&state)) else {
            return text_error(StatusCode::INTERNAL_SERVER_ERROR, "bad identity origin");
        };
        target.set_path("/signin");
        target.query_pairs_mut().append_pair("next", &next);
        return redirect(target.to_string());
    };
    let code =
        match super::edge::mint_edge_code(&state.pool, &session.user.id, &app.id, &host).await {
            Ok(code) => code,
            Err(e) => {
                tracing::error!(
                    error = format!("{e:#}"),
                    "identity edge authorize code mint failed"
                );
                return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
            }
        };
    url.set_path("/__noite/auth/callback");
    url.set_query(None);
    url.set_fragment(None);
    url.query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &state_param);
    redirect(url.to_string())
}

// Keep unused imports/constants from tripping warnings where helpers are
// only used by cfg(test) paths.
