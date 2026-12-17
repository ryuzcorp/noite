//! Loopback-only browser-beacon intake (`POST /v1/edge/beacon`).
//!
//! This is NOT a public tenant API: the edge hand-back forwards the
//! visitor's beacon here over loopback with trusted edge-set headers and
//! the boot-random edge secret. The bearer gate exempts the path (see
//! `auth.rs`); the handler requires both a loopback peer and the secret
//! (checked before the body is buffered), so a request through a platform
//! proxy or a direct hit on a public runner port can never spend budgets or
//! write telemetry.
//!
//! Trusted identity headers (edge-set, never body):
//!
//! - `X-Noite-Beacon-Project`: project (app) id the route resolved to.
//! - `X-Noite-Beacon-Env`: environment id on preview routes (absent =
//!   production).
//! - `X-Noite-Client-Ip`: the Caddy-attested client IP (budget key;
//!   unparsable/absent collapses to the per-project shared subject).
//! - `Host`: the visitor's host, for the same-host origin proof.
//!
//! Visitor headers forwarded as-is: `Origin`, `Sec-Fetch-Site`,
//! `User-Agent`, `Sec-CH-UA`, `Sec-CH-UA-Mobile`, `Cookie`. All enforcement
//! lives in [`crate::service::browser_telemetry::submit_beacon`]. Country is
//! deliberately not read: this intake has no peer-IP trust context for
//! `Cf-Ipcountry` (the access log's remote-IP rule does).

use axum::body::Bytes;
use axum::extract::{FromRequestParts, State};
use axum::http::{header, request::Parts, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use std::net::SocketAddr;

use crate::host::env_gate::cookie_value;
use crate::service::browser_telemetry::{submit_beacon, BeaconIdentity, BeaconRejection};
use crate::AppState;

/// Header carrying the boot-random edge-to-runner secret. The edge adds it
/// on its internal control calls; client copies are stripped at entry.
pub(crate) const EDGE_SECRET_HEADER: &str = "x-noite-edge-secret";

/// The direct TCP peer, loopback or a 403 rejection — as a
/// `FromRequestParts` extractor declared BEFORE the body extractor, so
/// the trust gate runs before a single body byte is buffered: a
/// non-loopback peer (or none: absent reads untrusted, never loopback)
/// cannot make the runner spend buffers, budgets, or writes. Parts
/// extractors run ahead of the consuming `Bytes` extractor in axum.
pub(crate) struct LoopbackPeer;

impl<S> FromRequestParts<S> for LoopbackPeer
where
    S: Send + Sync,
{
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let loopback = parts
            .extensions
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
            .is_some_and(|addr| addr.0.ip().to_canonical().is_loopback());
        if loopback {
            Ok(LoopbackPeer)
        } else {
            Err((StatusCode::FORBIDDEN, "untrusted hop"))
        }
    }
}

/// The boot-random edge secret as a `FromRequestParts` extractor declared
/// before any body extractor: an unauthenticated request can never buffer a
/// body or touch budgets. The comparison is constant-time.
pub(crate) struct EdgeSecret;

impl FromRequestParts<AppState> for EdgeSecret {
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let expected = state.config.edge_internal_secret.as_str();
        let got = header_str(&parts.headers, EDGE_SECRET_HEADER).unwrap_or("");
        if expected.is_empty()
            || got.is_empty()
            || !constant_time_eq::constant_time_eq(got.as_bytes(), expected.as_bytes())
        {
            return Err((StatusCode::FORBIDDEN, "untrusted hop"));
        }
        Ok(EdgeSecret)
    }
}

/// One header value as trimmed text, when present and valid UTF-8.
fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
}

/// The attested client IP for the budget subject: the edge-set header
/// only when it parses as an IP; anything else is unattested (`None` →
/// the per-project shared subject, so a missing header can never widen
/// a flooder's budget).
fn attested_client_ip(headers: &HeaderMap) -> Option<String> {
    let raw = header_str(headers, "x-noite-client-ip")?;
    let ip: std::net::IpAddr = raw.parse().ok()?;
    Some(ip.to_canonical().to_string())
}

/// The env-gate cookie value from the forwarded `Cookie` header, with the
/// shared `__Host-`-first precedence (and split-header handling) of the gate.
fn preset_cookie(headers: &HeaderMap) -> Option<String> {
    cookie_value(headers).map(str::to_string)
}

/// Plain-text refusal in the Outer beacon's shape.
fn refuse(status: StatusCode, text: &'static str) -> Response {
    (status, text).into_response()
}

/// `POST /v1/edge/beacon`: the only intake entry point. 204 on every
/// record/drop path; 403 untrusted hop or foreign origin; 404 unknown
/// project/env; 401 gated preview without the cookie; 413 past the
/// 16 KiB body cap; 400 bad JSON; 429 past a budget (+ `Retry-After`).
/// Parts extractors (the loopback gate) run before the body is read.
pub async fn beacon(
    State(state): State<AppState>,
    _peer: LoopbackPeer,
    _secret: EdgeSecret,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let identity = BeaconIdentity {
        project_id: header_str(&headers, "x-noite-beacon-project")
            .unwrap_or_default()
            .to_string(),
        environment_id: header_str(&headers, "x-noite-beacon-env")
            .unwrap_or_default()
            .to_string(),
        client_ip: attested_client_ip(&headers),
        host: header_str(&headers, header::HOST.as_str())
            .unwrap_or_default()
            .to_string(),
        sec_ch_ua_mobile: header_str(&headers, "sec-ch-ua-mobile").map(str::to_string),
        sec_ch_ua: header_str(&headers, "sec-ch-ua").map(str::to_string),
    };
    let origin = header_str(&headers, header::ORIGIN.as_str());
    let sec_fetch_site = header_str(&headers, "sec-fetch-site");
    let user_agent = header_str(&headers, header::USER_AGENT.as_str()).unwrap_or_default();
    let cookie = preset_cookie(&headers);
    match submit_beacon(
        &state,
        &identity,
        origin,
        sec_fetch_site,
        user_agent,
        cookie.as_deref(),
        &body,
    )
    .await
    {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(BeaconRejection::Forbidden) => refuse(StatusCode::FORBIDDEN, "foreign origin"),
        Err(BeaconRejection::NotFound) => refuse(StatusCode::NOT_FOUND, "unknown project"),
        Err(BeaconRejection::Unauthorized) => refuse(StatusCode::UNAUTHORIZED, "preview locked"),
        Err(BeaconRejection::TooLarge) => refuse(StatusCode::PAYLOAD_TOO_LARGE, "beacon too large"),
        Err(BeaconRejection::BadJson) => refuse(StatusCode::BAD_REQUEST, "bad beacon"),
        Err(BeaconRejection::TooMany { retry_after_secs }) => {
            let mut resp = refuse(StatusCode::TOO_MANY_REQUESTS, "too many beacon events");
            if let Ok(value) = retry_after_secs.to_string().parse() {
                resp.headers_mut().insert("retry-after", value);
            }
            resp
        }
        Err(BeaconRejection::Internal) => {
            refuse(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_cookie_accepts_host_prefix_and_prefers_it() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "__Host-noite_preview=hostvalue".parse().unwrap(),
        );
        assert_eq!(preset_cookie(&headers).as_deref(), Some("hostvalue"));

        // Legacy name still accepted (plain-http dev base).
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            "__noite_preview=legacyvalue".parse().unwrap(),
        );
        assert_eq!(preset_cookie(&headers).as_deref(), Some("legacyvalue"));

        // The host-locked cookie wins over a tossed legacy cookie regardless
        // of order.
        for raw in [
            "__Host-noite_preview=good; __noite_preview=evil",
            "__noite_preview=evil; __Host-noite_preview=good",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::COOKIE, raw.parse().unwrap());
            assert_eq!(preset_cookie(&headers).as_deref(), Some("good"), "{raw}");
        }

        // HTTP/2 split Cookie headers also keep __Host- precedence.
        let mut headers = HeaderMap::new();
        headers.append(header::COOKIE, "__noite_preview=evil".parse().unwrap());
        headers.append(header::COOKIE, "__Host-noite_preview=good".parse().unwrap());
        assert_eq!(preset_cookie(&headers).as_deref(), Some("good"));
    }
}
