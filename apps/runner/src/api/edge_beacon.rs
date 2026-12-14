//! Loopback-only browser-beacon intake (`POST /v1/edge/beacon`).
//!
//! This is NOT a public tenant API: the future edge hand-back forwards
//! the visitor's beacon here over loopback with trusted edge-set
//! headers, and this handler is the only caller. The bearer gate exempts
//! the path (see `auth.rs`) because loopback + the trusted headers ARE
//! the credential — a non-loopback peer is refused before anything is
//! read, so a direct hit on a public runner port can never spend
//! budgets or write telemetry.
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

use crate::host::env_gate::COOKIE_NAME;
use crate::service::browser_telemetry::{submit_beacon, BeaconIdentity, BeaconRejection};
use crate::AppState;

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

/// The env-gate cookie value from the forwarded `Cookie` header.
fn preset_cookie(headers: &HeaderMap) -> Option<String> {
    let raw = header_str(headers, header::COOKIE.as_str())?;
    for pair in raw.split(';') {
        let pair = pair.trim();
        if let Some(value) = pair
            .strip_prefix(COOKIE_NAME)
            .and_then(|rest| rest.strip_prefix('='))
        {
            return Some(value.trim().to_string());
        }
    }
    None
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
