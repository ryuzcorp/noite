//! Noite ID: the per-instance passkey identity provider served on `id.<base>`
//! (Pocket ID model) plus the OIDC provider apps connect to and the edge
//! hand-off contract (see [`edge`]).
//!
//! End users are a directory separate from operator `principal` rows. The
//! module owns its schema tables (`identity_*`), its own host-only
//! `__Host-noite_id_session` cookie, the public OIDC endpoints, the hosted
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
