//! Noite ID: the per-instance passkey identity provider served on `id.<base>`
//! (Pocket ID model) plus the OIDC provider apps connect to and the edge
//! hand-off contract (see [`edge`]).
//!
//! End users are a directory separate from operator `principal` rows. The
//! module owns its schema tables (`identity_*`), its own host-only
//! `__Host-noite_id_session` cookie, the public OIDC endpoints, the
//! sign-in/sign-up/account pages, and the `/api/v1/identity/*` admin API.

pub mod admin;
pub mod edge;
pub mod email;
pub mod jwt;
pub mod oidc;
pub mod operator;
pub mod pages;
pub mod redirect;
pub mod router;
pub mod store;

#[allow(unused_imports)]
pub use edge::EdgeIdentity;
#[allow(unused_imports)]
pub use store::{normalize_binding_host, SESSION_COOKIE};

// ---------------------------------------------------------------------------
// `max_age` freshness
// ---------------------------------------------------------------------------

/// Query parameter carrying a signed freshness reference through a
/// re-authentication redirect.
pub(crate) const FRESH_REF_PARAM: &str = "auth_ref";
/// Purpose names bound into a signed `auth_ref` scope.
pub(crate) const OAUTH_AUTHORIZE_FLOW: &str = "oauth_authorize";
pub(crate) const OIDC_AUTHORIZE_FLOW: &str = "oidc_authorize";
const FRESH_REF_TTL_MS: i64 = 10 * 60 * 1000;
const FRESH_REF_INFO: &[u8] = b"noite-identity-auth-ref-v1";

/// Parse an OIDC `max_age` query value: a non-negative integer number of
/// seconds. Absent is `Ok(None)`; present-but-malformed is `Err(())`.
pub(crate) fn parse_max_age(raw: Option<&str>) -> Result<Option<u64>, ()> {
    match raw {
        None => Ok(None),
        Some(raw) => {
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(());
            }
            raw.parse::<u64>().map(Some).map_err(|_| ())
        }
    }
}

/// The time of the session's last passkey assertion: the fresh passkey
/// session row created by login or step-up. Email-code sessions have none
/// and never satisfy `max_age`.
pub(crate) fn passkey_asserted_at(
    session: &store::SessionUser,
) -> Option<chrono::DateTime<chrono::Utc>> {
    if session.auth_method != store::AUTH_PASSKEY {
        return None;
    }
    crate::models::parse_time(&session.created_at)
}

/// Authentication time for OIDC `auth_time`: the session row's creation
/// time (passkey assertion or email-code login), in Unix seconds.
pub(crate) fn session_auth_time(session: &store::SessionUser) -> i64 {
    crate::models::parse_time(&session.created_at)
        .map(|t| t.timestamp())
        .unwrap_or(0)
}

fn assertion_satisfies_max_age(
    asserted: Option<chrono::DateTime<chrono::Utc>>,
    max_age: u64,
    now: chrono::DateTime<chrono::Utc>,
    flow_started: Option<chrono::DateTime<chrono::Utc>>,
) -> bool {
    let Some(asserted) = asserted else {
        return false;
    };
    if max_age == 0 {
        return flow_started.is_some_and(|start| asserted > start);
    }
    let elapsed = now.signed_duration_since(asserted);
    elapsed <= chrono::Duration::seconds(max_age.min(i64::MAX as u64) as i64)
}

/// Whether `session`'s last passkey assertion satisfies `max_age`.
///
/// For `max_age > 0` the assertion must be at most that many seconds old at
/// `now`. For `max_age == 0` (active re-authentication) it must have happened
/// after `flow_started`, the start of the authorization request that is being
/// checked: a pre-existing session never passes, while the fresh passkey
/// session minted by the step-up flow does.
pub(crate) fn session_satisfies_max_age(
    session: &store::SessionUser,
    max_age: u64,
    now: chrono::DateTime<chrono::Utc>,
    flow_started: Option<chrono::DateTime<chrono::Utc>>,
) -> bool {
    assertion_satisfies_max_age(passkey_asserted_at(session), max_age, now, flow_started)
}

/// Whether a stored passkey assertion time (Unix milliseconds) satisfies
/// `max_age`, using the same rule as [`session_satisfies_max_age`].
pub(crate) fn auth_time_satisfies_max_age(
    auth_time_ms: i64,
    max_age: u64,
    now: chrono::DateTime<chrono::Utc>,
    flow_started: Option<chrono::DateTime<chrono::Utc>>,
) -> bool {
    let asserted = if auth_time_ms > 0 {
        chrono::DateTime::from_timestamp_millis(auth_time_ms)
    } else {
        None
    };
    assertion_satisfies_max_age(asserted, max_age, now, flow_started)
}

/// The path+query with every `auth_ref` pair removed.
fn without_fresh_ref(path_and_query: &str) -> String {
    let (path, query) = path_and_query
        .split_once('?')
        .map_or((path_and_query, None), |(p, q)| (p, Some(q)));
    let Some(query) = query else {
        return path.to_string();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            let key = pair.split_once('=').map_or(*pair, |(k, _)| k);
            key != FRESH_REF_PARAM
        })
        .filter(|pair| !pair.is_empty())
        .collect();
    if kept.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{}", kept.join("&"))
    }
}

/// Canonical scope for a signed freshness reference: origin, purpose and the
/// request path+query with every `auth_ref` pair removed.
fn fresh_ref_scope(origin: &str, flow: &str, path_and_query: &str) -> String {
    format!("{origin}\n{flow}\n{}", without_fresh_ref(path_and_query))
}

/// Extract the raw `auth_ref` query value, if present.
pub(crate) fn fresh_ref_token(path_and_query: &str) -> Option<&str> {
    path_and_query
        .split_once('?')?
        .1
        .split('&')
        .find_map(|pair| pair.strip_prefix("auth_ref="))
        .filter(|token| !token.is_empty())
}

/// Whether a token's signed scope path+query carries exactly the named
/// single-valued parameters. Consent POSTs receive the original scope only
/// in a hidden field, so matching it against the form's validated authorize
/// parameters prevents replaying one flow's `auth_ref` on another flow.
pub(crate) fn fresh_ref_scope_matches(
    path_and_query: &str,
    path: &str,
    expected: &[(&str, Option<&str>)],
) -> bool {
    let Ok(url) = reqwest::Url::parse(&format!("http://scope.invalid{path_and_query}")) else {
        return false;
    };
    if url.path() != path {
        return false;
    }
    for (key, want) in expected {
        let mut values = url
            .query_pairs()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned());
        let got = values.next();
        if values.next().is_some() || got.as_deref() != *want {
            return false;
        }
    }
    true
}

/// Append (or replace) a signed freshness reference on a same-origin
/// path+query. The reference binds origin, purpose, request scope, `max_age`
/// and start time with the instance master key.
pub(crate) fn add_fresh_ref(
    master: &crate::credentials::master_key::MasterKey,
    origin: &str,
    flow: &str,
    path_and_query: &str,
    max_age: u64,
) -> anyhow::Result<String> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use hkdf::Hkdf;
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    let scope = fresh_ref_scope(origin, flow, path_and_query);
    let now = chrono::Utc::now().timestamp_millis();
    let payload = serde_json::json!({
        "at": now,
        "exp": now + FRESH_REF_TTL_MS,
        "max_age": max_age,
        "scope": crate::authority::bearer_digest(&scope),
    });
    let payload_bytes = serde_json::to_vec(&payload)?;
    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(None, master.as_bytes())
        .expand(FRESH_REF_INFO, &mut key)
        .map_err(|_| anyhow::anyhow!("HKDF expand failed"))?;
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("HMAC accepts any key length");
    mac.update(&payload_bytes);
    let mac_bytes = mac.finalize().into_bytes();
    let token = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(&payload_bytes),
        URL_SAFE_NO_PAD.encode(mac_bytes)
    );
    let base = without_fresh_ref(path_and_query);
    let separator = if base.contains('?') { '&' } else { '?' };
    Ok(format!("{base}{separator}{FRESH_REF_PARAM}={token}"))
}

/// Verify a signed freshness reference carried on `path_and_query` (which
/// includes it), matching origin, purpose, request scope and `max_age`.
/// Returns the request start time it attests.
pub(crate) fn verify_fresh_ref(
    master: &crate::credentials::master_key::MasterKey,
    origin: &str,
    flow: &str,
    path_and_query: &str,
    max_age: u64,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let token = fresh_ref_token(path_and_query)?;
    verify_fresh_ref_token(master, origin, flow, path_and_query, max_age, token)
}

/// Verify a raw `auth_ref` token against the scope path+query it was issued
/// for. Used by the consent POST, where the token travels in a form field.
pub(crate) fn verify_fresh_ref_token(
    master: &crate::credentials::master_key::MasterKey,
    origin: &str,
    flow: &str,
    path_and_query: &str,
    max_age: u64,
    token: &str,
) -> Option<chrono::DateTime<chrono::Utc>> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use hkdf::Hkdf;
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    if token.is_empty() || token.len() > 4096 {
        return None;
    }
    let (payload_part, mac_part) = token.split_once('.')?;
    let payload_bytes = URL_SAFE_NO_PAD.decode(payload_part).ok()?;
    let mac_bytes = URL_SAFE_NO_PAD.decode(mac_part).ok()?;
    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(None, master.as_bytes())
        .expand(FRESH_REF_INFO, &mut key)
        .ok()?;
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).ok()?;
    mac.update(&payload_bytes);
    mac.verify_slice(&mac_bytes).ok()?;
    let payload: serde_json::Value = serde_json::from_slice(&payload_bytes).ok()?;
    let at = payload.get("at")?.as_i64()?;
    let exp = payload.get("exp")?.as_i64()?;
    let stored_max_age = payload.get("max_age")?.as_u64()?;
    let stored_scope = payload.get("scope")?.as_str()?;
    let scope = fresh_ref_scope(origin, flow, path_and_query);
    if stored_max_age != max_age
        || stored_scope != crate::authority::bearer_digest(&scope)
        || exp <= chrono::Utc::now().timestamp_millis()
    {
        return None;
    }
    chrono::DateTime::from_timestamp_millis(at)
}

/// CSP `form-action` source for an already-validated redirect target. The
/// consent/logout forms POST same-origin and then 302 to this target;
/// Chromium enforces `form-action` on that redirect hop too. HTTP(S) targets
/// return their origin; a validated custom scheme (native clients such as
/// `myapp://cb`) returns `<scheme>:`. Rejects userinfo and dangerous schemes;
/// anything else is `None` (the caller keeps `form-action 'self'`).
pub(crate) fn validated_form_origin(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let scheme = url.scheme();
    if matches!(scheme, "http" | "https") {
        let host = url.host_str()?;
        return Some(match url.port() {
            Some(port) => format!("{}://{host}:{port}", scheme),
            None => format!("{scheme}://{host}"),
        });
    }
    let mut bytes = scheme.bytes();
    let first = bytes.next()?;
    if !first.is_ascii_alphabetic()
        || !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        || matches!(
            scheme,
            "javascript" | "data" | "vbscript" | "file" | "blob" | "about"
        )
    {
        return None;
    }
    Some(format!("{scheme}:"))
}

#[cfg(test)]
mod tests;
