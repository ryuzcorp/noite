//! Farol native telemetry ingress (stack spec §4.1): public Sentry envelope and
//! custom-event intake, mounted by the parent as bearer-free transport.
//!
//! This module owns the wire: bounded body reads, the Sentry envelope parse
//! (ported from the control worker's `lib/sentry-envelope.ts`), per-project
//! ingress-key checks, and a per-key rate bound. Storage goes through the
//! existing services — [`crate::service::errors::ingest`] for envelopes (so
//! fingerprinting, read-time symbolication and retention stay exactly the
//! telemetry ingest's) and [`crate::service::events::log_event`] for custom
//! events — so durability semantics live in one place and this module adds
//! no second write path.
//!
//! [`router`] serves the exact spec routes. Handlers authenticate their own
//! per-project ingress keys and never touch the bearer gate, so the parent
//! must mount this router *outside* `auth::require_bearer` (and keep the
//! permissive CORS layer in front of it: browser SDK tabs POST cross-origin
//! and rely on the open `access-control-allow-origin: *` answer).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api_error::ApiError;
use crate::host::errors::{SdkEvent, SdkFrame};
use crate::service;
use crate::AppState;

/// Largest envelope the browser-error ingest reads: one exception event is a
/// few KiB, so this bounds what a single tab can make the runner buffer.
/// Matches the worker's `ENVELOPE_MAX_BYTES`.
const ENVELOPE_MAX_BYTES: usize = 200 * 1024;
/// Largest custom-event body the runner buffers: events are a few hundred
/// bytes, so this only bounds what one caller can make us hold.
const INGEST_EVENT_MAX_BYTES: usize = 64 * 1024;
/// Clip for every stored envelope string: event payloads can embed whole
/// request bodies. Matches the worker's `MAX_TEXT` and the runner's
/// `host::errors::MAX_MESSAGE`.
const MAX_TEXT: usize = 2000;
/// Sustained per-key intake rate (requests per 60 s window). Matches the
/// worker's `DEFAULT_RPM`: the gate for an open-CORS endpoint is the key
/// check plus this bound, never the network origin.
const INGEST_RPM: u32 = 600;
const RATE_WINDOW: Duration = Duration::from_secs(60);
/// Cap on live rate-limit buckets: attacker-chosen keys must not grow memory
/// without bound (expired entries drop first, then one arbitrary entry —
/// buckets only throttle, so exact eviction order is not load-bearing).
const MAX_BUCKETS: usize = 4096;

/// Exact spec transport: the Sentry SDK posts the trailing-slash path (the
/// worker needed a dedicated slash middleware for it), so both spellings
/// land on the same handler rather than 404ing SDK retries.
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/ingest/sentry/{project_id}/envelope",
            post(sentry_envelope),
        )
        .route(
            "/ingest/sentry/{project_id}/envelope/",
            post(sentry_envelope),
        )
        .route("/ingest/events", post(ingest_events))
}

#[derive(Debug, Deserialize)]
struct EnvelopeQuery {
    #[serde(default)]
    sentry_key: Option<String>,
}

/// One parsed `event` item, already narrowed onto the runner's ingest shape.
#[derive(Debug, PartialEq)]
struct SentryEventItem {
    kind: String,
    message: String,
    frames: Vec<SentryFrameItem>,
    url: String,
    user_agent: String,
    source: &'static str,
    release: String,
    environment: String,
    timestamp_us: i64,
    trace_id: String,
}

#[derive(Debug, PartialEq)]
struct SentryFrameItem {
    function: String,
    in_app: bool,
    location: String,
}

/// The envelope key: the `sentry_key` query param wins, else the `sentry_key`
/// of the `X-Sentry-Auth` header. Empty when the SDK sent neither (the
/// service's key check then refuses, same as a wrong key).
fn request_key(query: &EnvelopeQuery, headers: &HeaderMap) -> String {
    if let Some(q) = query.sentry_key.as_deref() {
        let q = q.trim();
        if !q.is_empty() {
            return q.to_string();
        }
    }
    headers
        .get("x-sentry-auth")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_sentry_auth)
        .unwrap_or_default()
}

/// The `sentry_key` of an `X-Sentry-Auth` header (`Sentry sentry_key=.., ..`).
fn parse_sentry_auth(header: &str) -> Option<String> {
    let rest = header.strip_prefix("Sentry ")?;
    for part in rest.split(',') {
        let mut kv = part.split('=');
        if kv.next()?.trim() == "sentry_key" {
            let value = kv.collect::<Vec<_>>().join("=").trim().to_string();
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

/// Clip a stored string, keeping a UTF-8 boundary.
fn clip(s: &str) -> String {
    if s.len() <= MAX_TEXT {
        return s.to_string();
    }
    let mut end = MAX_TEXT;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// Read a string field: anything unexpected decodes to empty.
fn wstr<'a>(node: &'a Value, key: &str) -> &'a str {
    node.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Read a finite-number field: anything unexpected decodes to null.
fn wnum(node: &Value, key: &str) -> Option<f64> {
    node.get(key)
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
}

/// Read a list field: anything unexpected decodes to empty.
fn wlist<'a>(node: &'a Value, key: &str) -> &'a [Value] {
    node.get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Read a child object field: anything unexpected (including arrays)
/// decodes to null.
fn child<'a>(node: &'a Value, key: &str) -> Option<&'a Value> {
    node.get(key).filter(|v| v.is_object())
}

/// A string field with envelope-trace fallback (release, environment).
fn first_string(primary: &Value, fallback: Option<&Value>, key: &str) -> String {
    let direct = wstr(primary, key);
    if !direct.is_empty() {
        return direct.to_string();
    }
    match fallback {
        Some(t) => wstr(t, key).to_string(),
        None => String::new(),
    }
}

/// Prefix shared by every Sentry JavaScript SDK build name.
const BROWSER_SDK_PREFIX: &str = "sentry.javascript.";

/// Frontend SDK families: their `javascript`-platform events broke in a
/// browser tab (exact family match, never a substring).
fn is_browser_sdk_name(name: &str) -> bool {
    let Some(family) = name.strip_prefix(BROWSER_SDK_PREFIX) else {
        return false;
    };
    matches!(
        family,
        "angular" | "astro" | "browser" | "ember" | "gatsby" | "react" | "solid" | "svelte" | "vue"
    )
}

/// A Sentry number with no fraction renders without one (`21`, not `21.0`).
fn num_text(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// `filename:line:col` from a Sentry frame (any part may be missing).
fn frame_location(frame: &Value) -> String {
    let raw = wstr(frame, "filename");
    let filename = if raw.is_empty() {
        wstr(frame, "module")
    } else {
        raw
    };
    let Some(lineno) = wnum(frame, "lineno") else {
        return filename.to_string();
    };
    match wnum(frame, "colno") {
        Some(colno) => format!("{filename}:{}:{}", num_text(lineno), num_text(colno)),
        None => format!("{filename}:{}", num_text(lineno)),
    }
}

/// One wire frame onto the runner shape: non-objects decode to empty.
fn parse_frame(frame: &Value) -> SentryFrameItem {
    if !frame.is_object() {
        return SentryFrameItem {
            function: String::new(),
            in_app: false,
            location: String::new(),
        };
    }
    SentryFrameItem {
        function: clip(wstr(frame, "function")),
        in_app: frame.get("in_app") == Some(&Value::Bool(true)),
        location: clip(&frame_location(frame)),
    }
}

/// The primary exception: Sentry chains causes in `values`, last is newest.
fn primary_exception(payload: &Value) -> Option<&Value> {
    let exception = child(payload, "exception")?;
    wlist(exception, "values").iter().rfind(|v| v.is_object())
}

/// One event payload onto the runner shape (the query is stripped from the
/// page URL at this boundary: queries carry tokens and would split one
/// page's errors across issues).
fn map_sentry_event(payload: &Value, envelope_header: &Value) -> SentryEventItem {
    let (kind, message, frames) = match primary_exception(payload) {
        Some(exception) => {
            let frames: Vec<SentryFrameItem> = child(exception, "stacktrace")
                .map(|st| wlist(st, "frames"))
                .unwrap_or(&[])
                .iter()
                .map(parse_frame)
                .collect();
            let kind = wstr(exception, "type");
            let value = wstr(exception, "value");
            (
                clip(if kind.is_empty() { "Message" } else { kind }),
                clip(if value.is_empty() {
                    wstr(payload, "message")
                } else {
                    value
                }),
                frames,
            )
        }
        None => (
            "Message".to_string(),
            clip(wstr(payload, "message")),
            Vec::new(),
        ),
    };
    let request = child(payload, "request");
    let headers = request.and_then(|r| child(r, "headers"));
    let raw_url = request.map(|r| wstr(r, "url")).unwrap_or("");
    let url = raw_url
        .split('?')
        .next()
        .unwrap_or("")
        .split('#')
        .next()
        .unwrap_or("");
    let sdk_name = child(payload, "sdk").map(|s| wstr(s, "name")).unwrap_or("");
    let source: &'static str =
        if wstr(payload, "platform") == "javascript" && is_browser_sdk_name(sdk_name) {
            "browser"
        } else {
            "sdk"
        };
    let trace = child(envelope_header, "trace");
    SentryEventItem {
        kind,
        message,
        frames,
        url: clip(url),
        user_agent: clip(headers.map(|h| wstr(h, "User-Agent")).unwrap_or("")),
        source,
        release: clip(&first_string(payload, trace, "release")),
        environment: clip(&first_string(payload, trace, "environment")),
        timestamp_us: wnum(payload, "timestamp")
            .map(|ts| (ts * 1_000_000.0).round() as i64)
            .unwrap_or(0),
        trace_id: {
            let h = wstr(envelope_header, "event_id");
            if h.is_empty() {
                wstr(payload, "event_id").to_string()
            } else {
                h.to_string()
            }
        },
    }
}

fn into_sdk_event(item: &SentryEventItem) -> SdkEvent {
    SdkEvent {
        kind: item.kind.clone(),
        message: item.message.clone(),
        frames: item
            .frames
            .iter()
            .map(|f| SdkFrame {
                function: f.function.clone(),
                location: f.location.clone(),
                in_app: f.in_app,
            })
            .collect(),
        url: item.url.clone(),
        release: item.release.clone(),
        environment: item.environment.clone(),
        user_agent: item.user_agent.clone(),
        trace_id: item.trace_id.clone(),
        timestamp_us: item.timestamp_us,
        // `browser` for browser SDK events, `sdk` for everything else; the
        // ingest classifies the raw user agent and never stores it.
        source: item.source.to_string(),
    }
}

/// Parse one envelope line: blank lines and non-objects decode to null.
fn parse_json_line(line: &str) -> Option<Value> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    match serde_json::from_str(trimmed) {
        Ok(Value::Object(_)) => serde_json::from_str(trimmed).ok(),
        _ => None,
    }
}

/// Split one envelope body into stored `event` items. Returns Err on an
/// invalid envelope; an envelope with no events (sessions, transactions,
/// client reports) parses to empty and never reaches the runner.
fn parse_sentry_envelope(text: &str) -> Result<Vec<SentryEventItem>, ()> {
    let lines: Vec<&str> = text.split('\n').collect();
    let header = parse_json_line(lines.first().copied().unwrap_or("")).ok_or(())?;
    let mut events = Vec::new();
    let mut i = 1usize;
    while i < lines.len() {
        let Some(item_header) = parse_json_line(lines[i]) else {
            i += 1;
            continue;
        };
        i += 1;
        if let Some(length) = wnum(&item_header, "length") {
            // A sized payload (attachments, span batches): skip `length`
            // bytes without parsing, so binary bodies cannot desync the scan.
            let target = if length < 0.0 { 0 } else { length as u64 };
            let mut skipped: u64 = 0;
            while i < lines.len() && skipped < target {
                skipped += lines[i].len() as u64 + 1;
                i += 1;
            }
            continue;
        }
        if i >= lines.len() {
            break;
        }
        let Some(payload) = parse_json_line(lines[i]) else {
            i += 1;
            continue;
        };
        i += 1;
        if wstr(&item_header, "type") == "event" {
            events.push(map_sentry_event(&payload, &header));
        }
    }
    Ok(events)
}

/// One refusal for a wrong key, a missing key, or an unknown project number:
/// the response never reveals which projects exist.
fn refusal() -> ApiError {
    ApiError::not_found("unknown project or key")
}

struct Bucket {
    count: u32,
    reset_at: Instant,
}

/// Per-key intake bound: decisions never touch another key's counter, and the
/// map is capped so attacker-chosen keys cannot grow it without bound.
/// Bucket keys are key digests, never attacker bytes.
pub(crate) struct KeyRateLimiter {
    buckets: Mutex<HashMap<[u8; 32], Bucket>>,
    budget: u32,
    window: Duration,
}

impl KeyRateLimiter {
    fn new() -> Self {
        Self::with_budget(INGEST_RPM, RATE_WINDOW)
    }

    pub(crate) fn with_budget(budget: u32, window: Duration) -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
            budget,
            window,
        }
    }

    /// `Ok(remaining)` when the request may proceed, `Err(retry_after)` when
    /// the key is over budget. A poisoned lock fails open (the bound is an
    /// abuse backstop, not an auth decision); auth stays fail-closed.
    pub(crate) fn decision(&self, key: &str, now: Instant) -> Result<u32, Duration> {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(key.as_bytes());
        let mut id = [0u8; 32];
        id.copy_from_slice(&digest);
        let mut buckets = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(b) = buckets.get_mut(&id) {
            if b.reset_at > now {
                b.count += 1;
                if b.count > self.budget {
                    return Err(b.reset_at.saturating_duration_since(now));
                }
                return Ok(self.budget - b.count);
            }
        }
        if buckets.len() >= MAX_BUCKETS {
            buckets.retain(|_, b| b.reset_at > now);
            if buckets.len() >= MAX_BUCKETS {
                if let Some(oldest) = buckets.keys().next().cloned() {
                    buckets.remove(&oldest);
                }
            }
        }
        buckets.insert(
            id,
            Bucket {
                count: 1,
                reset_at: now + self.window,
            },
        );
        Ok(self.budget - 1)
    }
}

static INGEST_LIMITER: LazyLock<KeyRateLimiter> = LazyLock::new(KeyRateLimiter::new);

fn rate_limited(limiter: &KeyRateLimiter, key: &str) -> Option<axum::response::Response> {
    let retry_after = match limiter.decision(key, Instant::now()) {
        Ok(_) => return None,
        Err(retry_after) => retry_after,
    };
    let mut headers = HeaderMap::new();
    let secs = retry_after.as_secs().max(1).to_string();
    headers.insert(
        axum::http::header::RETRY_AFTER,
        HeaderValue::from_str(&secs).unwrap_or(HeaderValue::from_static("60")),
    );
    headers.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
    Some((StatusCode::TOO_MANY_REQUESTS, headers, "rate limited").into_response())
}

/// Sentry-compatible envelope ingest (`POST /ingest/sentry/:project_id/envelope/`).
///
/// The project number is app-addressed and the key is public by design (it
/// ships in the app's client bundle), so the only gates are the per-key rate
/// bound and the runner's key check — exactly the worker's posture. An
/// envelope with no events answers 200 without touching the database (the
/// worker never forwards those to the runner); more than one event is a 400
/// before any database work, so one fat body cannot multiply writes.
async fn sentry_envelope(
    State(state): State<AppState>,
    Path(project_id): Path<String>,
    Query(query): Query<EnvelopeQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let numeric = !project_id.is_empty() && project_id.bytes().all(|b| b.is_ascii_digit());
    let project_number: Option<i64> = if numeric {
        project_id.parse().ok()
    } else {
        None
    };
    let Some(project_number) = project_number else {
        return refusal().into_response();
    };
    let key = request_key(&query, &headers);
    if let Some(denied) = rate_limited(&INGEST_LIMITER, &key) {
        return denied;
    }
    if body.len() > ENVELOPE_MAX_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response();
    }
    let gzip = headers
        .get(axum::http::header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|enc| enc.to_ascii_lowercase().contains("gzip"));
    if gzip {
        // The runner has no gzip decoder on this path (fail-closed): SDKs
        // post identity by default, so this only refuses callers that opted
        // into compression. Supporting it needs a `flate2` dependency.
        return (StatusCode::BAD_REQUEST, "unsupported content-encoding").into_response();
    }
    let text = String::from_utf8_lossy(&body);
    let events = match parse_sentry_envelope(&text) {
        Ok(events) => events,
        Err(()) => {
            return (StatusCode::BAD_REQUEST, "invalid sentry envelope").into_response();
        }
    };
    if events.is_empty() {
        return Json(json!({ "fingerprints": [] })).into_response();
    }
    if events.len() > 1 {
        return (
            StatusCode::BAD_REQUEST,
            "envelope holds more than one event",
        )
            .into_response();
    }
    let batch = service::errors::SdkIngestBatch {
        project_id: project_number,
        key,
        events: events.iter().map(into_sdk_event).collect(),
    };
    match service::errors::ingest(&state, batch).await {
        Ok(fingerprints) => Json(json!({ "fingerprints": fingerprints })).into_response(),
        Err(e) => e.into_response(),
    }
}

/// Custom-event ingest (`POST /ingest/events`): the same per-project ingress
/// key as the envelope path, then straight into the existing event service
/// (which owns every field bound). Unknown numbers and wrong keys share the
/// envelope refusal.
/// Wire casing matches the envelope batch (`projectId`); the flattened
/// event fields keep their own service naming.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IngestEventBody {
    project_id: i64,
    key: String,
    #[serde(flatten)]
    event: service::events::LogBody,
}

async fn ingest_events(State(state): State<AppState>, body: Bytes) -> impl IntoResponse {
    if body.len() > INGEST_EVENT_MAX_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response();
    }
    let Ok(payload) = serde_json::from_slice::<IngestEventBody>(&body) else {
        return (StatusCode::BAD_REQUEST, "invalid event body").into_response();
    };
    if let Some(denied) = rate_limited(&INGEST_LIMITER, &payload.key) {
        return denied;
    }
    let app_id =
        match service::errors::resolve_ingest_app(&state.pool, payload.project_id, &payload.key)
            .await
        {
            Ok(app_id) => app_id,
            Err(e) => return e.into_response(),
        };
    match service::events::log_event(&state, &app_id, &payload.event).await {
        Ok(event_id) => Json(json!({ "ok": true, "id": event_id })).into_response(),
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    const CHROME_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";

    fn envelope_single() -> String {
        let header =
            json!({"event_id": "abc123", "trace": {"release": "1.0", "environment": "prod"}});
        let item_header = json!({"type": "event"});
        let payload = json!({
            "event_id": "abc123",
            "platform": "javascript",
            "sdk": {"name": "sentry.javascript.react"},
            "timestamp": 1710000000.5,
            "exception": {"values": [{"type": "TypeError", "value": "boom 42",
                "stacktrace": {"frames": [
                    {"function": "load", "filename": "https://shop.example/app.js", "lineno": 10, "colno": 2, "in_app": true},
                    {"function": "boot", "filename": "https://shop.example/app.js", "lineno": 1, "colno": 1, "in_app": true},
                ]}}]},
            "request": {"url": "https://shop.example/cart?token=secret#frag", "headers": {"User-Agent": CHROME_UA}},
            "release": "2.0",
            "environment": "staging",
            "message": "fallback",
        });
        format!("{header}\n{item_header}\n{payload}\n")
    }

    #[test]
    fn maps_browser_event_without_query_or_raw_ua() {
        let events = parse_sentry_envelope(&envelope_single()).expect("parses");
        assert_eq!(events.len(), 1);
        let e = &events[0];
        assert_eq!(e.kind, "TypeError");
        assert_eq!(e.message, "boom 42");
        // Wire order (oldest-first) is preserved; the ingest reverses it.
        assert_eq!(e.frames.len(), 2);
        assert_eq!(e.frames[0].function, "load");
        assert_eq!(e.frames[0].location, "https://shop.example/app.js:10:2");
        assert!(e.frames[0].in_app);
        assert_eq!(e.url, "https://shop.example/cart");
        assert_eq!(e.release, "2.0");
        assert_eq!(e.environment, "staging");
        assert_eq!(e.source, "browser");
        assert_eq!(e.timestamp_us, 1_710_000_000_500_000);
        assert_eq!(e.trace_id, "abc123");
        assert_eq!(e.user_agent, CHROME_UA);
    }

    #[test]
    fn non_browser_sdk_maps_to_sdk_source() {
        let text = envelope_single().replace("sentry.javascript.react", "sentry.python");
        let events = parse_sentry_envelope(&text).expect("parses");
        assert_eq!(events[0].source, "sdk");
    }

    #[test]
    fn message_only_event_defaults_to_message_kind() {
        let header = json!({"event_id": "e1"});
        let item = json!({"type": "event"});
        let payload = json!({"message": "plain note"});
        let text = format!("{header}\n{item}\n{payload}\n");
        let events = parse_sentry_envelope(&text).expect("parses");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "Message");
        assert_eq!(events[0].message, "plain note");
        assert!(events[0].frames.is_empty());
    }

    #[test]
    fn sessions_and_transactions_yield_no_events() {
        let header = json!({"event_id": "e1"});
        let item = json!({"type": "transaction"});
        let payload = json!({"type": "transaction", "spans": []});
        let text = format!("{header}\n{item}\n{payload}\n");
        assert!(parse_sentry_envelope(&text).expect("parses").is_empty());
    }

    #[test]
    fn sized_attachments_skip_without_desync() {
        let header = json!({"event_id": "e1"});
        let attach = json!({"type": "attachment", "length": 23});
        let item = json!({"type": "event"});
        let payload = json!({"message": "after attachment"});
        let text = format!("{header}\n{attach}\nBINARY-BYTES-HERE-PADDED!\n{item}\n{payload}\n");
        let events = parse_sentry_envelope(&text).expect("parses");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].message, "after attachment");
    }

    #[test]
    fn invalid_envelope_is_an_error() {
        assert!(parse_sentry_envelope("not json\n").is_err());
        assert!(parse_sentry_envelope("[1,2]\n").is_err());
        assert!(parse_sentry_envelope("").is_err());
    }

    #[test]
    fn sentry_auth_parses_key_param() {
        assert_eq!(
            parse_sentry_auth("Sentry sentry_version=7, sentry_key=abc123, sentry_client=x"),
            Some("abc123".to_string())
        );
        assert_eq!(parse_sentry_auth("Bearer abc"), None);
        assert_eq!(parse_sentry_auth("Sentry sentry_key=, other=1"), None);
        assert_eq!(parse_sentry_auth("Sentry other=1"), None);
    }

    #[test]
    fn limiter_denies_over_budget_and_isolates_keys() {
        let limiter = KeyRateLimiter::new();
        let now = Instant::now();
        for _ in 0..INGEST_RPM {
            assert!(limiter.decision("k1", now).is_ok());
        }
        assert!(limiter.decision("k1", now).is_err());
        assert!(limiter.decision("k2", now).is_ok());
        assert!(limiter.decision("k1", now + RATE_WINDOW).is_ok());
    }

    async fn harness() -> crate::api::tests::Harness {
        crate::api::tests::Harness::new().await
    }

    async fn seeded(h: &crate::api::tests::Harness) -> (String, i64, String) {
        let app = h
            .seed_app(&format!("tele-{}", crate::models::new_id()))
            .await;
        let key = crate::db::get_or_create_ingest_key(&h.state.pool, &app.id)
            .await
            .expect("ingest key");
        (app.id, key.project_id, key.key)
    }

    async fn post(
        router: Router<()>,
        uri: &str,
        content_type: &'static str,
        body: Bytes,
    ) -> (StatusCode, Vec<u8>) {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", content_type)
            .body(Body::from(body))
            .expect("request");
        let resp = router.oneshot(req).await.expect("oneshot");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .expect("body");
        (status, bytes.to_vec())
    }

    async fn open_issues(pool: &sqlx::SqlitePool, app_id: &str) -> usize {
        crate::db::list_error_issues(
            pool,
            app_id,
            "",
            Some(crate::models::IssueStatus::Open),
            None,
            200,
        )
        .await
        .expect("list")
        .len()
    }

    #[tokio::test]
    async fn unknown_project_and_wrong_key_share_one_refusal() {
        let h = harness().await;
        let (id, project_id, _key) = seeded(&h).await;
        let uri = format!("/ingest/sentry/{project_id}/envelope/?sentry_key=wrong");
        let (status, body) = post(
            router().with_state(h.state.clone()),
            &uri,
            "application/x-sentry-envelope",
            Bytes::from(envelope_single()),
        )
        .await;
        let (st2, body2) = post(
            router().with_state(h.state.clone()),
            "/ingest/sentry/999999/envelope/?sentry_key=wrong",
            "application/x-sentry-envelope",
            Bytes::from(envelope_single()),
        )
        .await;
        assert_eq!(
            (status, st2),
            (StatusCode::NOT_FOUND, StatusCode::NOT_FOUND)
        );
        assert_eq!(body, body2);
        assert_eq!(
            String::from_utf8(body).expect("refusal is text"),
            "unknown project or key"
        );
        // A wrong key writes nothing, even for the real app.
        assert_eq!(open_issues(&h.state.pool, &id).await, 0);
    }

    #[tokio::test]
    async fn valid_envelope_stores_occurrence_without_pii() {
        let h = harness().await;
        let (id, project_id, key) = seeded(&h).await;
        let uri = format!("/ingest/sentry/{project_id}/envelope/?sentry_key={key}");
        let (status, body) = post(
            router().with_state(h.state.clone()),
            &uri,
            "application/x-sentry-envelope",
            Bytes::from(envelope_single()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).expect("json");
        let fps = v
            .get("fingerprints")
            .and_then(Value::as_array)
            .expect("fps");
        assert_eq!(fps.len(), 1);
        let fp = fps[0].as_str().expect("fp str");
        let detail = service::errors::get(&h.state, &id, fp, None)
            .await
            .expect("detail");
        assert_eq!(detail.events.len(), 1);
        let ev = &detail.events[0];
        // Query and fragment never reach storage; the UA is classified, and
        // the raw string exists in no column the read path can return.
        assert_eq!(ev.url, "https://shop.example/cart");
        assert_eq!(ev.browser, "Chrome");
        assert_eq!(ev.os, "Windows");
        assert_eq!(ev.release, "2.0");
        assert_eq!(ev.environment, "staging");
    }

    #[tokio::test]
    async fn multi_event_envelope_is_refused_before_any_write() {
        let h = harness().await;
        let (id, project_id, key) = seeded(&h).await;
        let header = json!({"event_id": "e1"});
        let item = json!({"type": "event"});
        let payload = json!({"message": "one"});
        let text = format!("{header}\n{item}\n{payload}\n{item}\n{payload}\n");
        let uri = format!("/ingest/sentry/{project_id}/envelope/?sentry_key={key}");
        let (status, _) = post(
            router().with_state(h.state.clone()),
            &uri,
            "application/x-sentry-envelope",
            Bytes::from(text),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(open_issues(&h.state.pool, &id).await, 0);
    }

    #[tokio::test]
    async fn oversize_envelope_is_refused_before_any_write() {
        let h = harness().await;
        let (id, project_id, key) = seeded(&h).await;
        let big = format!(
            "{}\n{}\n{}\n",
            json!({"event_id": "e1"}),
            json!({"type": "event"}),
            json!({"message": "x".repeat(ENVELOPE_MAX_BYTES)}),
        );
        assert!(big.len() > ENVELOPE_MAX_BYTES);
        let uri = format!("/ingest/sentry/{project_id}/envelope/?sentry_key={key}");
        let (status, _) = post(
            router().with_state(h.state.clone()),
            &uri,
            "application/x-sentry-envelope",
            Bytes::from(big),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(open_issues(&h.state.pool, &id).await, 0);
    }

    #[tokio::test]
    async fn gzip_envelope_fails_closed() {
        let h = harness().await;
        let (_id, project_id, key) = seeded(&h).await;
        let req = Request::builder()
            .method("POST")
            .uri(format!(
                "/ingest/sentry/{project_id}/envelope/?sentry_key={key}"
            ))
            .header("content-type", "application/x-sentry-envelope")
            .header("content-encoding", "gzip")
            .body(Body::from(Bytes::from(envelope_single())))
            .expect("request");
        let resp = router()
            .with_state(h.state.clone())
            .oneshot(req)
            .await
            .expect("oneshot");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn events_ingest_needs_key_and_shape() {
        let h = harness().await;
        let (id, project_id, key) = seeded(&h).await;
        let body =
            json!({"projectId": project_id, "key": "wrong", "channel": "ops", "event": "deploy"});
        let (status, _) = post(
            router().with_state(h.state.clone()),
            "/ingest/events",
            "application/json",
            Bytes::from(body.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let body = json!({"projectId": project_id, "key": key, "channel": "ops"});
        let (status, _) = post(
            router().with_state(h.state.clone()),
            "/ingest/events",
            "application/json",
            Bytes::from(body.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body =
            json!({"projectId": project_id, "key": key, "channel": "ops", "event": "deploy"});
        let (status, _) = post(
            router().with_state(h.state.clone()),
            "/ingest/events",
            "application/json",
            Bytes::from(body.to_string()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let feed = service::events::list(&h.state, &id, None, None, None)
            .await
            .expect("feed");
        assert_eq!(feed.len(), 1);
        assert_eq!(feed[0].event, "deploy");
    }
}
