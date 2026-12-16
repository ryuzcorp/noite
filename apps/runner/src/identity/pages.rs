//! Hosted pages, passkey ceremonies and browser-facing endpoints on
//! `id.<base>`: edge authorize hand-off, passkey sign-in/sign-up, account
//! management (own passkeys + connected apps), and email recovery codes.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use axum::{
    extract::{Form, OriginalUri, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    Json,
};
use base64::{
    engine::general_purpose::URL_SAFE, engine::general_purpose::URL_SAFE_NO_PAD, Engine as _,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::farol_auth::{client_ip, PeerIp};
use crate::api::farol_ingest::KeyRateLimiter;
use crate::authority::webauthn::{self, Rp};
use crate::models::now_iso;
use crate::AppState;

use super::store::{self, normalize_binding_host, SessionUser, User};

const CEREMONY_TIMEOUT_MS: u64 = 60_000;
const BODY_MAX: usize = 16 * 1024;

/// Email-code abuse backstops (in addition to the per-code/per-user DB caps).
static EMAIL_REQUEST_IP: LazyLock<KeyRateLimiter> =
    LazyLock::new(|| KeyRateLimiter::with_budget(10, Duration::from_secs(60)));
static EMAIL_REQUEST_TARGET: LazyLock<KeyRateLimiter> =
    LazyLock::new(|| KeyRateLimiter::with_budget(3, Duration::from_secs(15 * 60)));
static EMAIL_VERIFY_IP: LazyLock<KeyRateLimiter> =
    LazyLock::new(|| KeyRateLimiter::with_budget(10, Duration::from_secs(60)));

// ---------------------------------------------------------------------------
// Small response helpers
// ---------------------------------------------------------------------------

pub(crate) fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

pub(crate) fn text_error(status: StatusCode, message: &'static str) -> Response {
    no_store((status, message).into_response())
}

pub(crate) fn json_error(
    status: StatusCode,
    error: &'static str,
    description: &'static str,
) -> Response {
    no_store(
        (
            status,
            Json(json!({ "error": error, "error_description": description })),
        )
            .into_response(),
    )
}

pub(crate) fn rate_limited(retry_after: Duration) -> Response {
    let mut res = json_error(
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limited",
        "Too many attempts; slow down and retry",
    );
    let secs = retry_after.as_secs().max(1).to_string();
    if let Ok(v) = HeaderValue::from_str(&secs) {
        res.headers_mut().insert(header::RETRY_AFTER, v);
    }
    res
}

pub(crate) fn limited(limiter: &KeyRateLimiter, key: &str) -> Option<Response> {
    match limiter.decision(key, Instant::now()) {
        Ok(_) => None,
        Err(retry_after) => Some(rate_limited(retry_after)),
    }
}

pub(crate) fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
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

fn percent_decode_simple(raw: &str) -> String {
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
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Server-side `next` sanitizer: only a same-origin path is kept. Backslashes,
/// control characters, encoded tab/CR/LF, and any shape the browser URL parser
/// can normalize to a protocol-relative `//` URL fall back to `/account`.
pub(crate) fn sanitize_next_path(raw: Option<&str>) -> String {
    const DEFAULT: &str = "/account";
    let Some(raw) = raw.filter(|s| !s.is_empty() && s.len() <= 2048) else {
        return DEFAULT.to_string();
    };
    let lower = raw.to_ascii_lowercase();
    if !raw.starts_with('/')
        || raw.starts_with("//")
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
        || lower.contains("%09")
        || lower.contains("%0a")
        || lower.contains("%0d")
        || lower.contains("%5c")
    {
        return DEFAULT.to_string();
    }
    let decoded = percent_decode_simple(raw);
    if decoded.starts_with("//")
        || decoded.starts_with("/\\")
        || decoded.chars().any(|c| c.is_control() || c == '\\')
    {
        return DEFAULT.to_string();
    }
    let joined = format!("http://next.invalid{raw}");
    match reqwest::Url::parse(&joined) {
        Ok(url)
            if url.host_str() == Some("next.invalid")
                && url.username().is_empty()
                && url.password().is_none() =>
        {
            let mut out = url.path().to_string();
            if let Some(q) = url.query() {
                out.push('?');
                out.push_str(q);
            }
            if let Some(f) = url.fragment() {
                out.push('#');
                out.push_str(f);
            }
            if !out.starts_with('/') || out.starts_with("//") {
                return DEFAULT.to_string();
            }
            out
        }
        _ => DEFAULT.to_string(),
    }
}

pub(crate) fn redirect(location: String) -> Response {
    let mut res = (StatusCode::FOUND, "").into_response();
    match HeaderValue::from_str(&location) {
        Ok(value) => {
            res.headers_mut().insert(header::LOCATION, value);
            no_store(res)
        }
        Err(_) => text_error(StatusCode::BAD_REQUEST, "invalid redirect"),
    }
}

pub(crate) fn set_cookie_value(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{}={}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={}",
        store::SESSION_COOKIE,
        token,
        store::SESSION_ABSOLUTE_SECS
    ))
    .expect("session token is base64url")
}

pub(crate) fn clear_cookie_value() -> HeaderValue {
    HeaderValue::from_static(
        "__Host-noite_id_session=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
    )
}

pub(crate) fn with_cookie(mut res: Response, cookie: HeaderValue) -> Response {
    res.headers_mut().append(header::SET_COOKIE, cookie);
    no_store(res)
}

// ---------------------------------------------------------------------------
// Origin / host helpers
// ---------------------------------------------------------------------------

pub(crate) fn identity_origin(state: &AppState) -> String {
    state.config.public_identity_origin()
}

pub(crate) fn rp(state: &AppState) -> Rp {
    let origin = identity_origin(state);
    let rp_id = reqwest::Url::parse(&origin)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_else(|| format!("id.{}", state.config.base_domain));
    Rp { rp_id, origin }
}

/// Mutating browser endpoints require proof the call came from our own page
/// (exact Origin, or a Referer under the identity origin).
pub(crate) fn same_origin_identity(state: &AppState, headers: &HeaderMap) -> bool {
    let origin = identity_origin(state);
    if let Some(request_origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        return request_origin == origin;
    }
    if let Some(referer) = headers.get(header::REFERER).and_then(|v| v.to_str().ok()) {
        return referer == origin || referer.starts_with(&format!("{origin}/"));
    }
    false
}

/// Logout POST proof: exact Origin, or `Sec-Fetch-Site: same-origin` when a
/// browser omits Origin. Cross-site and absent signals are both refused.
pub(crate) fn same_origin_or_fetch_site(state: &AppState, headers: &HeaderMap) -> bool {
    let origin = identity_origin(state);
    match headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        Some(request_origin) => request_origin == origin,
        None => headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) == Some("same-origin"),
    }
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
pub(crate) async fn current_session(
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
pub(crate) async fn require_session(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<SessionUser, Response> {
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

pub(crate) fn user_id_b64(user_id: &str) -> String {
    URL_SAFE_NO_PAD.encode(user_id.as_bytes())
}

pub(crate) struct ParsedRegistration {
    pub(crate) cred_id: String,
    pub(crate) client_data: Vec<u8>,
    pub(crate) attestation_object: Vec<u8>,
    pub(crate) transports: String,
}

pub(crate) fn parse_registration(value: &Value) -> Result<ParsedRegistration, ()> {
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

pub(crate) fn register_public_key(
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
const HELPERS: &str = r#"const $=id=>document.getElementById(id);const err=m=>{const e=$('err');if(e)e.textContent=m||''};const b64enc=b=>btoa(String.fromCharCode(...new Uint8Array(b))).replace(/\+/g,'-').split('/').join('_').replace(/=+$/,'');const b64dec=s=>{s=s.replace(/-/g,'+').replace(/_/g,'/');while(s.length%4)s+='=';const bin=atob(s);const b=new Uint8Array(bin.length);for(let i=0;i<bin.length;i++)b[i]=bin.charCodeAt(i);return b.buffer;};async function postJSON(path,body){const r=await fetch(path,{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify(body)});const j=await r.json();if(!r.ok)throw new Error(j.error_description||j.error||('HTTP '+r.status));return j;}function safeNext(){const h=$('next');const n=h?h.value:'/account';try{const u=new URL(n,location.origin);if(u.origin!==location.origin)return '/account';if(!u.pathname.startsWith('/')||u.pathname.startsWith('//'))return '/account';return u.pathname+u.search+u.hash;}catch(e){return '/account';}}function go(){location.href=safeNext();}"#;

pub(crate) fn page(title: &str, heading: &str, body: &str, script: &str, next: &str) -> Response {
    page_with_form_action(title, heading, body, script, next, "")
}

/// [`page`] with an extra `form-action` source for a validated redirect
/// target (consent POSTs 302-bounce there, and Chromium checks the hop).
pub(crate) fn page_with_form_action(
    title: &str,
    heading: &str,
    body: &str,
    script: &str,
    next: &str,
    extra_form_action: &str,
) -> Response {
    let nonce = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 16]>());
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{title} · Noite ID</title>\
         <style nonce=\"{nonce}\">{css}</style></head>\
         <body><main><h1>{heading}</h1>{body}<input type=\"hidden\" id=\"next\" value=\"{next_attr}\"><p id=\"err\" class=\"err\"></p></main>\
         <script nonce=\"{nonce}\" type=\"module\">{helpers}{script}</script></body></html>",
        css = CSS,
        helpers = HELPERS,
        next_attr = escape_html(next),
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
                     frame-ancestors 'none'; base-uri 'none'; form-action 'self'{extra_form_action}"
                ),
            ),
        ],
        Html(html),
    )
        .into_response()
}

const SIGNIN_JS: &str = "const cfg=await (await fetch('/identity/config')).json();if(cfg.email_login)$('email-box').hidden=false;$('login').addEventListener('click',async()=>{err('');try{const o=await postJSON('/identity/login/options',{});const pk=o.publicKey;pk.challenge=b64dec(pk.challenge);pk.allowCredentials=(pk.allowCredentials||[]).map(c=>({...c,id:b64dec(c.id)}));const cred=await navigator.credentials.get({publicKey:pk});const r=cred.response;const body={challenge_id:o.challenge_id,credential:{id:cred.id,type:cred.type,response:{clientDataJSON:b64enc(r.clientDataJSON),authenticatorData:b64enc(r.authenticatorData),signature:b64enc(r.signature)}}};if(r.userHandle)body.credential.response.userHandle=b64enc(r.userHandle);await postJSON('/identity/login/complete',body);go();}catch(e){err(e.message)}});$('email-request').addEventListener('click',async()=>{err('');try{await postJSON('/identity/email/request',{email:$('email-input').value});err('If that account exists, a code is on its way.');}catch(e){err(e.message)}});$('email-complete').addEventListener('click',async()=>{err('');try{await postJSON('/identity/email/complete',{email:$('email-input').value,code:$('code-input').value});go();}catch(e){err(e.message)}});";

const SIGNUP_JS: &str = r#"const invite=location.hash.slice(1)||new URLSearchParams(location.search).get('invite')||'';const cfg=await (await fetch('/identity/config')).json();if(!invite&&!cfg.signup_open){err('Sign-up is closed. Ask an administrator for an invitation link.');$('signup').disabled=true;}if(invite){$('invite').textContent='You are accepting an invitation.';try{const me=await (await fetch('/identity/me')).json();if(me.user){$('claim').hidden=false;$('claim').addEventListener('click',async()=>{err('');try{const done=await postJSON('/identity/operator/claim',{token:invite});location.href=done.continue_url||'/account';}catch(e){err(e.message)}});}}catch(e){}}$('signup').addEventListener('click',async()=>{err('');try{const email=$('email').value,name=$('name').value,username=$('username').value;const o=await postJSON('/identity/register/options',{invite_token:invite,email,name,username});const pk=o.publicKey;pk.challenge=b64dec(pk.challenge);pk.user.id=b64dec(pk.user.id);pk.excludeCredentials=(pk.excludeCredentials||[]).map(c=>({...c,id:b64dec(c.id)}));const cred=await navigator.credentials.create({publicKey:pk});const r=cred.response;const done=await postJSON('/identity/register/complete',{challenge_id:o.challenge_id,invite_token:invite,email,name,username,credential:{id:cred.id,type:cred.type,response:{clientDataJSON:b64enc(r.clientDataJSON),attestationObject:b64enc(r.attestationObject),transports:r.getTransports?r.getTransports():[]}}});if(done.continue_url){location.href=done.continue_url;}else if(done.email_verification_sent&&done.user&&done.user.email_verified===false){$('verify-box').hidden=false;$('verify').addEventListener('click',async()=>{err('');try{await postJSON('/identity/email/verify',{code:$('verify-code').value});go();}catch(e){err(e.message)}});}else{go();}}catch(e){err(e.message)}});"#;

const ACCOUNT_JS: &str = r#"const me=await (await fetch('/identity/me')).json();if(!me.user){location.href='/signin?next='+encodeURIComponent('/account');}else{$('who').textContent=(me.user.name||me.user.preferred_username||me.user.email||me.user.id);$('meta').textContent=[me.user.email,me.user.preferred_username].filter(Boolean).join(' · ');$('groups').textContent=(me.user.groups||[]).join(', ')||'(none)';function renderApps(){const apps=$('apps');apps.textContent='';(me.apps||[]).forEach(a=>{const li=document.createElement('li');li.textContent=a.name+' — '+a.scopes.join(' ');const b=document.createElement('button');b.textContent='Disconnect';b.addEventListener('click',async()=>{b.disabled=true;try{await postJSON('/identity/apps/'+encodeURIComponent(a.client_id)+'/disconnect',{});me.apps=(me.apps||[]).filter(x=>x.client_id!==a.client_id);renderApps();}catch(e){err(e.message);b.disabled=false}});li.appendChild(b);apps.appendChild(li);});if(!(me.apps||[]).length)apps.appendChild(document.createElement('li')).textContent='No connected apps.';}renderApps();function renderProjects(){const ul=$('projects');ul.textContent='';(me.projects||[]).forEach(p=>{const li=document.createElement('li');li.textContent=(p.project_name||p.project_id)+' — '+p.host;const b=document.createElement('button');b.textContent='Revoke';b.addEventListener('click',async()=>{b.disabled=true;try{await postJSON('/identity/projects/'+encodeURIComponent(p.project_id)+'/disconnect',{});me.projects=(me.projects||[]).filter(x=>x.project_id!==p.project_id);renderProjects();}catch(e){err(e.message);b.disabled=false}});li.appendChild(b);ul.appendChild(li);});if(!(me.projects||[]).length)ul.appendChild(document.createElement('li')).textContent='No authorized projects.';}renderProjects();async function loadPasskeys(){const list=await (await fetch('/identity/passkeys')).json();const ul=$('passkeys');ul.textContent='';(list.passkeys||[]).forEach(k=>{const li=document.createElement('li');li.textContent=(k.label||'Passkey '+k.id.slice(0,10))+' — created '+k.created_at+(k.last_used_at?' — last used '+k.last_used_at:'');const b=document.createElement('button');b.textContent='Remove';b.addEventListener('click',async()=>{if(!confirm('Remove this passkey?'))return;const r=await fetch('/identity/passkeys/'+encodeURIComponent(k.id),{method:'DELETE'});if(!r.ok){err('Could not remove');return;}loadPasskeys();});li.appendChild(b);ul.appendChild(li);});if(!(list.passkeys||[]).length)ul.appendChild(document.createElement('li')).textContent='No passkeys yet.';}loadPasskeys();$('add-passkey').addEventListener('click',async()=>{err('');try{const o=await postJSON('/identity/passkeys/options',{});const pk=o.publicKey;pk.challenge=b64dec(pk.challenge);pk.user.id=b64dec(pk.user.id);pk.excludeCredentials=(pk.excludeCredentials||[]).map(c=>({...c,id:b64dec(c.id)}));const cred=await navigator.credentials.create({publicKey:pk});const r=cred.response;await postJSON('/identity/passkeys/complete',{challenge_id:o.challenge_id,credential:{id:cred.id,type:cred.type,response:{clientDataJSON:b64enc(r.clientDataJSON),attestationObject:b64enc(r.attestationObject),transports:r.getTransports?r.getTransports():[]}}});loadPasskeys();}catch(e){err(e.message)}});$('logout').addEventListener('click',async()=>{try{await postJSON('/identity/logout',{});}catch(e){}location.href='/signin';});}"#;

async fn signin_page(next: &str) -> Response {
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
        next,
    )
}

async fn signup_page(next: &str) -> Response {
    page(
        "Sign up",
        "Create your Noite ID",
        "<p id=\"invite\">Sign up with a passkey.</p>\
         <input id=\"email\" type=\"email\" autocomplete=\"email\" placeholder=\"you@example.com\">\
         <input id=\"name\" autocomplete=\"name\" placeholder=\"Full name\">\
         <input id=\"username\" autocomplete=\"username\" placeholder=\"Username (optional)\">\
         <button id=\"signup\">Create passkey</button>\
         <button id=\"claim\" hidden>Link this Noite ID account</button>\
         <div id=\"verify-box\" hidden><hr><p>Enter the code sent to your email to verify it.</p>\
         <input id=\"verify-code\" inputmode=\"numeric\" autocomplete=\"one-time-code\" placeholder=\"6-digit code\">\
         <button id=\"verify\">Verify email</button></div>\
         <p class=\"meta\">Already have an account? <a href=\"/signin\">Sign in</a></p>",
        SIGNUP_JS,
        next,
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
         <h2>Authorized projects</h2><ul id=\"projects\"></ul>\
         <button id=\"logout\">Sign out</button>",
        ACCOUNT_JS,
        "/account",
    )
}

pub(super) async fn home(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match current_session(&state, &headers).await {
        Ok(Some(_)) => redirect("/account".to_string()),
        _ => redirect("/signin".to_string()),
    }
}

pub(super) async fn signin(Query(q): Query<HashMap<String, String>>) -> Response {
    signin_page(&sanitize_next_path(q.get("next").map(String::as_str))).await
}

pub(super) async fn signup(Query(q): Query<HashMap<String, String>>) -> Response {
    signup_page(&sanitize_next_path(q.get("next").map(String::as_str))).await
}

pub(super) async fn account() -> Response {
    account_page().await
}

async fn sign_out_current(state: &AppState, headers: &HeaderMap) {
    if let Some(token) = identity_cookie(headers) {
        if let Ok(Some(session)) = store::load_session(&state.pool, &token).await {
            if let Ok(mut conn) = state.pool.acquire().await {
                let _ = store::revoke_session(&mut conn, &session.session_id).await;
            }
        }
    }
}

/// Whether `hint` is a valid Noite ID-signed `id_token_hint` for the current
/// browser session (or any valid hint when no session cookie is present).
pub(crate) async fn id_token_hint_matches(
    state: &AppState,
    headers: &HeaderMap,
    hint: Option<&str>,
) -> bool {
    let Some(hint) = hint.filter(|h| !h.is_empty() && h.len() <= 4096) else {
        return false;
    };
    let Ok(jwks) = super::jwt::jwks(&state.pool).await else {
        return false;
    };
    let Ok(payload) = super::jwt::verify_jwt(&jwks, hint) else {
        return false;
    };
    let Some(sub) = payload.get("sub").and_then(|v| v.as_str()) else {
        return false;
    };
    match current_session(state, headers).await {
        Ok(Some(session)) => session.user.id == sub,
        Ok(None) => true,
        Err(_) => false,
    }
}

/// `GET /logout`: only signs out when a matching `id_token_hint` proves the
/// RP request; otherwise renders a confirmation page whose POST performs it.
pub(super) async fn logout_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if id_token_hint_matches(
        &state,
        &headers,
        params.get("id_token_hint").map(String::as_str),
    )
    .await
    {
        sign_out_current(&state, &headers).await;
        return with_cookie(redirect("/signin".to_string()), clear_cookie_value());
    }
    page(
        "Sign out",
        "Sign out of Noite ID?",
        "<p>Sign out of Noite ID on this browser?</p>\
         <form method=\"post\" action=\"/logout\">\
         <input type=\"hidden\" name=\"confirm\" value=\"1\">\
         <button type=\"submit\">Sign out</button></form>",
        "",
        "/account",
    )
}

pub(super) async fn config_info(State(state): State<AppState>) -> Response {
    let open = store::signup_open(&state.pool).await.unwrap_or(false);
    no_store(
        Json(json!({
            "signup_open": open,
            "email_login": super::email::email_login_enabled(&state.config),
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
    let (_, token) =
        match store::create_session(&mut tx, &stored.user_id, store::AUTH_PASSKEY).await {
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
            Ok(None) => match crate::authority::operator::peek_invitation(&state.pool, token).await
            {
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
                        "operator invitation lookup failed"
                    );
                    return json_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "authority_unavailable",
                        "Identity authority unavailable",
                    );
                }
            },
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

pub(crate) fn validate_email(email: &str) -> bool {
    email.is_empty()
        || (!email.contains([' ', '\r', '\n', '<', '>'])
            && email
                .split_once('@')
                .is_some_and(|(l, d)| !l.is_empty() && d.contains('.')))
}

fn spawn_email_code_for_user(
    pool: sqlx::SqlitePool,
    cfg: Arc<crate::config::Config>,
    user_id: String,
    email: String,
) {
    tokio::spawn(async move {
        match store::issue_email_code(&pool, &user_id).await {
            Ok(code) => {
                if let Err(e) = super::email::send_login_code(&cfg, &email, &code).await {
                    tracing::warn!(error = %e, "identity login code email failed");
                }
            }
            Err(e) => tracing::error!(error = format!("{e:#}"), "identity email code issue failed"),
        }
    });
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
    let mut linked_principal: Option<String> = None;
    let mut email_verified = false;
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
            match store::consume_invitation(&mut tx, token).await {
                Ok(Some(inv)) => {
                    if !inv.email.is_empty() {
                        email = inv.email;
                        email_verified = true;
                    }
                    if name.is_empty() {
                        name = inv.name;
                    }
                    invite_groups = inv.groups;
                }
                Ok(None) => {
                    match crate::authority::operator::consume_invitation(&mut tx, token).await {
                        Ok(Some(inv)) => {
                            if !inv.email.is_empty() {
                                email = inv.email;
                                email_verified = true;
                            }
                            if name.is_empty() {
                                name = inv.name;
                            }
                            invite_groups = inv.groups;
                            linked_principal = Some(inv.principal_id);
                        }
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
                    }
                }
                Err(_) => {
                    return json_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "authority_unavailable",
                        "Identity authority unavailable",
                    );
                }
            }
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
    if let Err(e) = store::insert_user(
        &mut *tx,
        &pending_user_id,
        &email,
        email_verified,
        &username,
        &name,
    )
    .await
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
    if let Some(principal_id) = &linked_principal {
        if let Err(e) =
            crate::authority::operator::link_identity(&mut tx, principal_id, &pending_user_id).await
        {
            tracing::warn!(error = format!("{e:?}"), "operator invitation link failed");
            return json_error(
                StatusCode::CONFLICT,
                "invite_unavailable",
                "This invitation is no longer available",
            );
        }
        if let Err(e) =
            crate::authority::operator::consume_other_link_invitations(&mut tx, principal_id).await
        {
            tracing::error!(
                error = format!("{e:#}"),
                "consume other link invitations failed"
            );
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    }
    let (_, token) =
        match store::create_session(&mut tx, &pending_user_id, store::AUTH_PASSKEY).await {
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
    let mut email_verification_sent = false;
    if let Some(user) = &user {
        if !user.email.is_empty()
            && !user.email_verified
            && super::email::email_login_enabled(&state.config)
        {
            // Share the per-target verification-mail budget with the
            // email-code request endpoint so open sign-up cannot be used to
            // mail-bomb an address.
            let target_key = format!("email-request-target:{}", user.email.to_ascii_lowercase());
            if limited(&EMAIL_REQUEST_TARGET, &target_key).is_none() {
                spawn_email_code_for_user(
                    state.pool.clone(),
                    state.config.clone(),
                    user.id.clone(),
                    user.email.clone(),
                );
                email_verification_sent = true;
            }
        }
    }
    let continue_url = linked_principal.map(|_| {
        format!(
            "{}/auth/signin?next=%2Fauth%2Faccount",
            state.config.public_api_origin()
        )
    });
    let body = match user {
        Some(user) => json!({
            "user": user_json(&user, &groups),
            "email_verification_sent": email_verification_sent,
            "continue_url": continue_url,
        }),
        None => json!({
            "user": { "id": pending_user_id },
            "email_verification_sent": email_verification_sent,
            "continue_url": continue_url,
        }),
    };
    with_cookie(
        no_store(Json(body).into_response()),
        set_cookie_value(&token),
    )
}

// ---------------------------------------------------------------------------
// Email login / verification codes
// ---------------------------------------------------------------------------

pub(super) async fn email_request(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: PeerIp,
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
    let ip = client_ip(&headers, peer.0);
    if let Some(res) = limited(&EMAIL_REQUEST_IP, &format!("email-request-ip:{ip}")) {
        return res;
    }
    if let Some(res) = limited(
        &EMAIL_REQUEST_TARGET,
        &format!("email-request-target:{}", email.to_ascii_lowercase()),
    ) {
        return res;
    }
    if !super::email::email_login_enabled(&state.config) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "email_not_configured",
            "Email sign-in is not configured on this instance",
        );
    }
    if validate_email(&email) && !email.is_empty() {
        // Lookup, code issue and SMTP delivery all happen off the response
        // path so the timing is identical whether or not the email exists.
        let pool = state.pool.clone();
        let cfg = state.config.clone();
        tokio::spawn(async move {
            if let Ok(Some(user)) = store::get_user_by_email(&pool, &email).await {
                if !user.disabled && !user.email.is_empty() {
                    match store::issue_email_code(&pool, &user.id).await {
                        Ok(code) => {
                            if let Err(e) =
                                super::email::send_login_code(&cfg, &user.email, &code).await
                            {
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
        });
    }
    no_store(Json(json!({ "ok": true })).into_response())
}

pub(super) async fn email_complete(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: PeerIp,
    Json(body): Json<Value>,
) -> Response {
    if !same_origin_identity(&state, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
        );
    }
    let ip = client_ip(&headers, peer.0);
    if let Some(res) = limited(&EMAIL_VERIFY_IP, &format!("email-verify-ip:{ip}")) {
        return res;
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
    let mut user = match store::get_user_by_email(&state.pool, &email).await {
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
            // Persist per-code/per-user failed-attempt counters.
            let _ = tx.commit().await;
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
    // Possession of the code proves control of the stored address. Re-read
    // verification state inside the transaction; if this is the first
    // verification of an unverified account, claim it like Void's takeover:
    // drop every passkey/session/token/consent the account carried, so a
    // squatter who registered someone else's email cannot retain access.
    let fresh: Result<Option<(String, i64)>, sqlx::Error> =
        sqlx::query_as("SELECT email, email_verified FROM identity_user WHERE id = ?")
            .bind(&user.id)
            .fetch_optional(&mut *tx)
            .await;
    let Some((stored_email, verified)) = (match fresh {
        Ok(row) => row,
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "identity email verification re-read failed"
            );
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    }) else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "authority_unavailable",
            "Identity authority unavailable",
        );
    };
    if !stored_email.is_empty() {
        let first_verification = verified == 0;
        if let Err(e) = store::mark_email_verified(&mut tx, &user.id).await {
            tracing::error!(
                error = format!("{e:#}"),
                "identity email verify mark failed"
            );
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
        if first_verification {
            if let Err(e) = store::take_over_unverified_account(&mut tx, &user.id).await {
                tracing::error!(
                    error = format!("{e:#}"),
                    "identity account takeover revoke failed"
                );
                return json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "authority_unavailable",
                    "Identity authority unavailable",
                );
            }
        }
        user.email_verified = true;
    }
    let (_, token) = match store::create_session(&mut tx, &user.id, store::AUTH_EMAIL_CODE).await {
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

/// Verify (or recover) the signed-in user's email with a 6-digit code sent
/// at sign-up or requested via the sign-in form.
pub(super) async fn email_verify(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: PeerIp,
    Json(body): Json<Value>,
) -> Response {
    if !same_origin_identity(&state, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
        );
    }
    let ip = client_ip(&headers, peer.0);
    if let Some(res) = limited(&EMAIL_VERIFY_IP, &format!("email-verify-ip:{ip}")) {
        return res;
    }
    let session = match require_session(&state, &headers).await {
        Ok(s) => s,
        Err(res) => return res,
    };
    let code = body
        .get("code")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "invalid_code",
            "That code is invalid or expired",
        );
    }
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
    match store::consume_email_code(&mut tx, &session.user.id, &code).await {
        Ok(true) => {}
        Ok(false) => {
            let _ = tx.commit().await;
            return json_error(
                StatusCode::UNAUTHORIZED,
                "invalid_code",
                "That code is invalid or expired",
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
    if let Err(e) = store::mark_email_verified(&mut tx, &session.user.id).await {
        tracing::error!(
            error = format!("{e:#}"),
            "identity email verify mark failed"
        );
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
    let user = match store::get_user(&state.pool, &session.user.id).await {
        Ok(Some(user)) => user,
        _ => {
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            );
        }
    };
    let groups = store::user_group_names(&state.pool, &user.id)
        .await
        .unwrap_or_default();
    no_store(Json(json!({ "user": user_json(&user, &groups) })).into_response())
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
    let projects = store::list_edge_consents(&state.pool, &session.user.id)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|c| {
            json!({
                "project_id": c.project_id,
                "project_name": c.project_name,
                "host": c.host,
                "granted_at": c.granted_at,
            })
        })
        .collect::<Vec<_>>();
    no_store(
        Json(json!({
            "user": user_json(&session.user, &groups),
            "apps": apps,
            "projects": projects,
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

async fn refuse_email_code_passkey_change(
    state: &AppState,
    session: &store::SessionUser,
) -> Option<Response> {
    if session.auth_method == store::AUTH_PASSKEY {
        return None;
    }
    match crate::authority::operator::identity_is_linked(&state.pool, &session.user.id).await {
        Ok(true) => Some(json_error(
            StatusCode::FORBIDDEN,
            "passkey_required",
            "Verify with a passkey before changing passkeys on an operator-linked account",
        )),
        Ok(false) => None,
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "operator link check failed before passkey change"
            );
            Some(json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority_unavailable",
                "Identity authority unavailable",
            ))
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
    if let Some(res) = refuse_email_code_passkey_change(&state, &session).await {
        return res;
    }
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
    if let Some(res) = refuse_email_code_passkey_change(&state, &session).await {
        return res;
    }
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
    if let Some(res) = refuse_email_code_passkey_change(&state, &session).await {
        return res;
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
    if !same_origin_or_fetch_site(&state, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "Logout requires a same-origin request",
        );
    }
    sign_out_current(&state, &headers).await;
    let is_form = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("application/x-www-form-urlencoded"));
    if is_form {
        with_cookie(redirect("/signin".to_string()), clear_cookie_value())
    } else {
        with_cookie(
            no_store(Json(json!({ "ok": true })).into_response()),
            clear_cookie_value(),
        )
    }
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

pub(super) async fn disconnect_project(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(project_id): Path<String>,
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
    match store::revoke_edge_consent(&state.pool, &session.user.id, &project_id).await {
        Ok(_) => no_store(Json(json!({ "ok": true })).into_response()),
        Err(e) => {
            tracing::error!(error = format!("{e:#}"), "identity project revoke failed");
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
/// under any base, a live environment/preview host (legacy
/// `<label>.<slug>.<base>` or flat `<slug>-p-<hash>.<base>`), or a verified
/// custom domain.
pub(crate) async fn app_serves_host(
    pool: &sqlx::SqlitePool,
    cfg: &crate::config::Config,
    app: &crate::models::App,
    host: &str,
) -> Result<bool, sqlx::Error> {
    let host = normalize_binding_host(host);
    let bases = cfg.tenant_bases();
    if bases
        .iter()
        .any(|base| format!("{}.{}", app.slug, base).eq_ignore_ascii_case(&host))
    {
        return Ok(true);
    }
    if let Some(route) =
        crate::host::preview_auth::resolve_environment_route(pool, &bases, &host).await
    {
        if route.app_id == app.id {
            return Ok(true);
        }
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

struct EdgeTarget {
    app: crate::models::App,
    url: reqwest::Url,
    host: String,
    state_param: String,
}

#[allow(clippy::result_large_err)]
async fn validate_edge_target(
    state: &AppState,
    project: Option<String>,
    return_to: Option<String>,
    state_param: Option<String>,
) -> Result<EdgeTarget, Response> {
    let Some(project_id) = project.filter(|s| !s.is_empty() && s.len() <= 128) else {
        return Err(text_error(StatusCode::BAD_REQUEST, "project is required"));
    };
    let Some(state_param) = state_param.filter(|s| !s.is_empty() && s.len() <= 512) else {
        return Err(text_error(StatusCode::BAD_REQUEST, "state is required"));
    };
    let Some(return_to) = return_to.filter(|s| !s.is_empty() && s.len() <= 2048) else {
        return Err(text_error(StatusCode::BAD_REQUEST, "return_to is required"));
    };
    let Ok(url) = reqwest::Url::parse(&return_to) else {
        return Err(text_error(
            StatusCode::BAD_REQUEST,
            "return_to must be an absolute URL",
        ));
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
        return Err(text_error(
            StatusCode::BAD_REQUEST,
            "return_to must be an absolute http(s) URL",
        ));
    }
    let app = match crate::db::get_app(&state.pool, &project_id).await {
        Ok(Some(app)) => app,
        Ok(None) => return Err(text_error(StatusCode::NOT_FOUND, "project not found")),
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "identity edge authorize app lookup failed"
            );
            return Err(text_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority unavailable",
            ));
        }
    };
    let host = url.host_str().unwrap_or_default().to_string();
    match app_serves_host(&state.pool, &state.config, &app, &host).await {
        Ok(true) => {}
        Ok(false) => {
            return Err(text_error(
                StatusCode::BAD_REQUEST,
                "return_to host does not belong to project",
            ));
        }
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "identity edge authorize host lookup failed"
            );
            return Err(text_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "authority unavailable",
            ));
        }
    }
    Ok(EdgeTarget {
        app,
        url,
        host,
        state_param,
    })
}

async fn edge_callback_redirect(state: &AppState, user_id: &str, target: EdgeTarget) -> Response {
    let code = match super::edge::mint_edge_code(&state.pool, user_id, &target.app.id, &target.host)
        .await
    {
        Ok(code) => code,
        Err(e) => {
            tracing::error!(
                error = format!("{e:#}"),
                "identity edge authorize code mint failed"
            );
            return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
        }
    };
    let mut url = target.url;
    url.set_path("/__noite/auth/callback");
    url.set_query(None);
    url.set_fragment(None);
    url.query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &target.state_param);
    redirect(url.to_string())
}

fn edge_consent_page(target: &EdgeTarget) -> Response {
    let body = format!(
        "<p>Authorize <b>{}</b> at <b>{}</b> to receive your Noite ID identity \
         (name, verified email and groups)?</p>\
         <form method=\"post\" action=\"/edge/consent\">\
         <input type=\"hidden\" name=\"project\" value=\"{}\">\
         <input type=\"hidden\" name=\"return_to\" value=\"{}\">\
         <input type=\"hidden\" name=\"state\" value=\"{}\">\
         <button type=\"submit\" name=\"decision\" value=\"allow\">Allow</button> \
         <button type=\"submit\" name=\"decision\" value=\"deny\">Deny</button></form>",
        escape_html(&target.app.name),
        escape_html(&target.host),
        escape_html(&target.app.id),
        escape_html(target.url.as_str()),
        escape_html(&target.state_param),
    );
    let extra = super::validated_form_origin(target.url.as_str())
        .map(|origin| format!(" {origin}"))
        .unwrap_or_default();
    page_with_form_action(
        "Authorize project",
        &format!("Authorize {}", target.app.name),
        &body,
        "",
        "/account",
        &extra,
    )
}

pub(super) async fn edge_authorize(
    State(state): State<AppState>,
    Query(q): Query<EdgeAuthorizeQuery>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let target = match validate_edge_target(&state, q.project, q.return_to, q.state).await {
        Ok(target) => target,
        Err(res) => return res,
    };
    let session = match current_session(&state, &headers).await {
        Ok(session) => session,
        Err(_) => return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable"),
    };
    let Some(session) = session else {
        let next = next_path(&uri);
        let Ok(mut url) = reqwest::Url::parse(&identity_origin(&state)) else {
            return text_error(StatusCode::INTERNAL_SERVER_ERROR, "bad identity origin");
        };
        url.set_path("/signin");
        url.query_pairs_mut().append_pair("next", &next);
        return redirect(url.to_string());
    };
    let consented =
        match store::edge_consent_exists(&state.pool, &session.user.id, &target.app.id).await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!(
                    error = format!("{e:#}"),
                    "identity edge consent lookup failed"
                );
                return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
            }
        };
    if !consented {
        return edge_consent_page(&target);
    }
    edge_callback_redirect(&state, &session.user.id, target).await
}

pub(super) async fn edge_consent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if !same_origin_or_fetch_site(&state, &headers) {
        return json_error(
            StatusCode::FORBIDDEN,
            "cross_origin_refused",
            "This endpoint requires a same-origin request",
        );
    }
    let session = match current_session(&state, &headers).await {
        Ok(Some(session)) => session,
        Ok(None) => return text_error(StatusCode::UNAUTHORIZED, "session required"),
        Err(_) => return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable"),
    };
    let target = match validate_edge_target(
        &state,
        form.get("project").cloned(),
        form.get("return_to").cloned(),
        form.get("state").cloned(),
    )
    .await
    {
        Ok(target) => target,
        Err(res) => return res,
    };
    if form.get("decision").map(String::as_str) != Some("allow") {
        let mut res = page(
            "Access denied",
            "Access denied",
            "<p>The request to share your identity was denied.</p>",
            "",
            "/account",
        );
        *res.status_mut() = StatusCode::FORBIDDEN;
        return res;
    }
    let mut tx = match state.pool.begin_with("BEGIN IMMEDIATE").await {
        Ok(tx) => tx,
        Err(_) => return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable"),
    };
    if store::save_edge_consent(&mut tx, &session.user.id, &target.app.id, &target.host)
        .await
        .is_err()
    {
        return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
    }
    if tx.commit().await.is_err() {
        return text_error(StatusCode::SERVICE_UNAVAILABLE, "authority unavailable");
    }
    edge_callback_redirect(&state, &session.user.id, target).await
}

#[cfg(test)]
mod tests {
    use super::sanitize_next_path;

    #[test]
    fn next_path_rejects_off_origin_and_browser_normalized_values() {
        assert_eq!(sanitize_next_path(None), "/account");
        assert_eq!(sanitize_next_path(Some("")), "/account");
        for bad in [
            "//evil.example/",
            "/\\evil.example/",
            "https://evil.example/account",
            "/\t/evil.example/",
            "/%09/evil.example/",
            "/%0a/%0d/evil.example/",
            "/%5cevil.example/",
            "/%2f%2fevil.example/",
            "/foo#bar", // fragments are stripped? still same-origin if valid
        ] {
            let got = sanitize_next_path(Some(bad));
            if bad == "/foo#bar" {
                assert_eq!(got, "/foo#bar");
            } else {
                assert_eq!(got, "/account", "bad next: {bad}");
            }
        }
        let authorize =
            "/authorize?client_id=x&redirect_uri=https%3A%2F%2Fapp.example%2Fcb&state=s";
        assert_eq!(sanitize_next_path(Some(authorize)), authorize);
        assert_eq!(sanitize_next_path(Some("/account?x=1")), "/account?x=1");
    }
}
