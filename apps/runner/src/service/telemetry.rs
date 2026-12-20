//! Instance telemetry admin surface: the effective state, the stored
//! preference, and the exact payload a send would post. One implementation
//! behind `GET`/`PUT
//! /v1/admin/telemetry` (REST).

//! Browser telemetry: the per-project beacon switch and the loopback
//! beacon intake behind it (direct-ingress telemetry backend slice).
//!
//! The switch is a durable per-project setting with its own table
//! (`project_browser_telemetry`, absent = ON) — never a `project_edge`
//! column, whose delete-on-default writer could silently reset an
//! explicit opt-out. [`browser_get`]/[`browser_set`] are the service surface the v2
//! settings projection drives.
//!
//! [`submit_beacon`] is the intake the future edge hand-back calls over
//! loopback. Identity arrives only through trusted edge-set headers
//! (project, optional environment, attested client IP, host) — never the
//! body, which is visitor-writable. Enforcement order mirrors the Outer
//! beacon it ports: project/env exists → same-host origin proof → DB
//! setting recheck (opt-out drops 204) → bot drop → env-gate cookie for
//! gated previews → DB-backed budgets (600/hr/client, 10 000/hr/project,
//! 429 + `Retry-After`) → 16 KiB body cap → JSON parse → record. Cheap
//! drops run before budget spends, so bots and opt-outs burn no budget.

use chrono::{DateTime, Utc};

use crate::api_error::ApiError;
use crate::db;
use crate::telemetry::accesslog::{device_classify, ref_source};
use crate::telemetry::errors::{ingest_browser, BrowserEvent};
use crate::telemetry::metrics::now_us;
use crate::telemetry::telemetry_report::{self, TelemetryStatus};
use crate::AppState;

pub async fn get(state: &AppState) -> Result<TelemetryStatus, ApiError> {
    status(state).await.map_err(ApiError::from_anyhow)
}

/// Store the operator's preference. While a kill switch locks telemetry the
/// preference still changes; the effective state does not.
pub async fn set(state: &AppState, enabled: bool) -> Result<TelemetryStatus, ApiError> {
    let stored = if enabled { "1" } else { "0" };
    db::set_setting(&state.pool, db::TELEMETRY_ENABLED, stored)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    status(state).await.map_err(ApiError::from_anyhow)
}

async fn status(state: &AppState) -> anyhow::Result<TelemetryStatus> {
    telemetry_report::status(&state.pool, &state.config, state.started_at).await
}

/// Beacons the intake buffers past the budgets: script events are a few
/// hundred bytes, so this bounds what one tab can make the runner hold.
pub const BEACON_MAX_BYTES: usize = 16 * 1024;
/// Per-client hourly beacon budget (Outer parity).
pub const BEACON_CLIENT_LIMIT: i64 = 600;
/// Per-project hourly beacon budget (Outer parity).
pub const BEACON_PROJECT_LIMIT: i64 = 10_000;
/// Message cap applied before storage (the error store clips again).
const MESSAGE_MAX_CHARS: usize = 1000;
/// Stack cap applied before storage (the error store clips again).
const STACK_MAX_CHARS: usize = 4000;
/// `spa_path` dimension cap, the access log's path bound.
const PAGE_PATH_MAX_BYTES: usize = 256;

/// Beacon-local bot markers: the access-log classifier's Bot/CLI classes
/// plus headless/automation/fetch UAs it counts as real browsers
/// (`HeadlessChrome`, Lighthouse, Playwright go-reporters, script fetch
/// clients). An empty UA is a bot too — the script always sends one.
const BOT_MARKERS: &[&str] = &[
    "bot",
    "crawl",
    "spider",
    "slurp",
    "mediapartners",
    "headless",
    "lighthouse",
    "preview",
    "playwright",
    "selenium",
    "puppeteer",
    "phantom",
    "jsdom",
    "curl",
    "wget",
    "python",
    "go-http",
    "httpclient",
    "axios",
    "httpie",
    "node-fetch",
    "okhttp",
    "scrapy",
];

/// Whether a User-Agent is a bot/non-browser fetch for beacon purposes.
pub fn is_beacon_bot(user_agent: &str) -> bool {
    let ua = user_agent.trim();
    if ua.is_empty() {
        return true;
    }
    let lower = ua.to_lowercase();
    if BOT_MARKERS.iter().any(|m| lower.contains(m)) {
        return true;
    }
    matches!(device_classify(ua).0, "Bot" | "CLI")
}

/// Strip `?...`/`#...` off every path-bearing token (anything holding
/// `/`): ids and tokens in messages and stacks must never carry the
/// query or fragment, including relative paths like `a/b?x=1` that no
/// scheme check would catch. Whitespace is preserved — unlike a
/// split/join port, stack lines stay lines.
pub fn scrub_url_query(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for chunk in text.split_inclusive(|c: char| c.is_whitespace()) {
        let core_end = chunk.len()
            - chunk
                .chars()
                .rev()
                .take_while(|c| c.is_whitespace())
                .map(char::len_utf8)
                .sum::<usize>();
        let (core, tail) = chunk.split_at(core_end);
        let core = if core.contains('/') {
            match core.find(['?', '#']) {
                Some(cut) => &core[..cut],
                None => core,
            }
        } else {
            core
        };
        out.push_str(core);
        out.push_str(tail);
    }
    out
}

/// Keep the first `max` characters (never splitting mid-character).
pub fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Strip the query and fragment a beacon path arrived with.
fn clean_path(path: &str) -> &str {
    path.split(['?', '#']).next().unwrap_or("")
}

/// Truncate to `max` bytes at a character boundary.
fn truncate_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// The switch as served: ON unless the project explicitly turned it off.
pub async fn browser_get(state: &AppState, id: &str) -> Result<bool, ApiError> {
    let app = super::projects::get(state, id).await?;
    db::get_browser_telemetry(&state.pool, &app.id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))
}

/// Set the switch. The caller (v2 settings) owns the scope check and
/// audit; this writer only persists.
pub async fn browser_set(
    state: &AppState,
    id: &str,
    enabled: bool,
    updated_by: &str,
) -> Result<bool, ApiError> {
    let app = super::projects::get(state, id).await?;
    db::set_browser_telemetry(&state.pool, &app.id, enabled, updated_by)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(enabled)
}

/// Trusted edge-set identity for one beacon: every value comes from a
/// header the edge set (loopback peer enforced by the handler), never
/// from the visitor-writable body.
#[derive(Debug, Clone)]
pub struct BeaconIdentity {
    /// `X-Noite-Beacon-Project`: the project (app) id the route resolved to.
    pub project_id: String,
    /// `X-Noite-Beacon-Env`: the environment id on preview routes; empty
    /// on production routes.
    pub environment_id: String,
    /// `X-Noite-Client-Ip`: the edge-attested client IP, when it parsed.
    pub client_ip: Option<String>,
    /// The `Host` the visitor asked for (edge-forwarded), for the
    /// same-host origin proof.
    pub host: String,
    /// Forwarded `Sec-CH-UA-Mobile` request hint (visitor-controlled, used
    /// only for device classification like the access-log path).
    pub sec_ch_ua_mobile: Option<String>,
    /// Forwarded `Sec-CH-UA` request hint (visitor-controlled, used for
    /// browser classification such as Brave).
    pub sec_ch_ua: Option<String>,
}

/// How a beacon submission was refused, mapped 1:1 onto the wire status
/// by the handler. Drops that answer 204 are not refusals — they return
/// `Ok(BeaconOutcome::Dropped)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BeaconRejection {
    /// No same-host proof (foreign `Origin`, no fetch metadata).
    Forbidden,
    /// Unknown project or environment (or env not owned by the project).
    NotFound,
    /// Gated preview without a valid env-gate cookie.
    Unauthorized,
    /// Body past [`BEACON_MAX_BYTES`].
    TooLarge,
    /// Body is not JSON.
    BadJson,
    /// A budget is spent; retry after this many seconds.
    TooMany { retry_after_secs: i64 },
    /// Storage failed; the handler answers 500.
    Internal,
}

/// What a submission did once enforcement passed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeaconOutcome {
    /// Recorded (error stored, or pageview dims folded).
    Recorded,
    /// Answered 204 without recording: opt-out, bot, unknown `type`, or
    /// a pageview path the intake never counts.
    Dropped,
}

/// `YYYY-MM-DDTHH:00:00Z` for an epoch-microsecond instant (the
/// `app_hour_dim` bucket shape).
fn hour_bucket(us: i64) -> String {
    DateTime::<Utc>::from_timestamp_micros(us)
        .map(|d| d.format("%Y-%m-%dT%H:00:00Z").to_string())
        .unwrap_or_default()
}

/// Seconds until the current budget window rolls over (at least 1).
fn retry_after_secs(now_us: i64) -> i64 {
    let into_hour = (now_us / 1_000_000).rem_euclid(3600);
    (3600 - into_hour).max(1)
}

/// Same-host proof: `Sec-Fetch-Site: same-origin`, else the `Origin`
/// host must equal the forwarded `Host` (scheme/port-insensitive,
/// case-insensitive). No proof, no intake.
pub fn same_host_proof(origin: Option<&str>, sec_fetch_site: Option<&str>, host: &str) -> bool {
    if sec_fetch_site.is_some_and(|s| s.eq_ignore_ascii_case("same-origin")) {
        return true;
    }
    let Some(origin) = origin else { return false };
    let after_scheme = origin.split("://").nth(1).unwrap_or(origin);
    let authority = after_scheme.split('/').next().unwrap_or(after_scheme);
    // A userinfo `@` makes the authority ambiguous (`host@evil` parses
    // as userinfo `host` at real host `evil`): never same-host proof.
    if authority.contains('@') {
        return false;
    }

    fn strip_port(a: &str) -> &str {
        // `host:port` — but a bracketed IPv6 literal carries its port
        // after the bracket; anything else splits at the last colon.
        if a.starts_with('[') {
            match a.find(']') {
                Some(end) => &a[..=end],
                None => a,
            }
        } else {
            match a.rsplit_once(':') {
                Some((h, _)) => h,
                None => a,
            }
        }
    }

    strip_port(authority).eq_ignore_ascii_case(strip_port(host.trim()))
}

/// Whether the env-gate cookie (HMAC legacy or live preview session)
/// admits this environment. Only consulted for gated previews.
async fn env_cookie_admits(
    state: &AppState,
    app: &crate::models::App,
    env: &crate::models::Environment,
    cookie: Option<&str>,
) -> bool {
    let Some(value) = cookie.map(str::trim).filter(|v| !v.is_empty()) else {
        return false;
    };
    if crate::edge::env_gate::verify_cookie(&state.config, value).as_deref()
        == Some(env.id.as_str())
    {
        return true;
    }
    let route = db::EnvironmentRoute {
        id: env.id.clone(),
        app_id: app.id.clone(),
        app_slug: app.slug.clone(),
        label: env.label.clone(),
        git_ref: env.git_ref.clone(),
        listen_port: env.listen_port,
        public: env.public,
        desired_state: env.desired_state,
        asleep_since: env.asleep_since.clone(),
        last_deployed_at: env.last_deployed_at.clone(),
    };
    crate::edge::preview_auth::verify_preview_session(&state.pool, &route, value).await
}

/// The loopback beacon intake. `origin`/`sec_fetch_site`/`user_agent`/
/// `cookie` are the forwarded visitor headers the edge passed through;
/// `body` is the raw (not yet size-checked) beacon JSON.
///
/// Enforcement, in order: project/env exists → same-host origin proof →
/// DB setting recheck (opt-out drops) → bot drop → env-gate cookie on
/// gated previews → DB budgets → body cap → JSON → record by `type`.
/// Unknown types drop 204 like the Outer beacon.
#[allow(clippy::too_many_arguments)]
pub async fn submit_beacon(
    state: &AppState,
    identity: &BeaconIdentity,
    origin: Option<&str>,
    sec_fetch_site: Option<&str>,
    user_agent: &str,
    cookie: Option<&str>,
    body: &[u8],
) -> Result<BeaconOutcome, BeaconRejection> {
    // Project/env existence: identity is edge-set, so these headers are
    // the routing truth; anything unknown is a plain 404.
    let app = db::get_app(&state.pool, identity.project_id.trim())
        .await
        .map_err(|_| BeaconRejection::Internal)?
        .ok_or(BeaconRejection::NotFound)?;
    let env_id = identity.environment_id.trim();
    let env = if env_id.is_empty() {
        None
    } else {
        let env = db::get_environment(&state.pool, env_id)
            .await
            .map_err(|_| BeaconRejection::Internal)?;
        match env {
            Some(env) if env.app_id == app.id => Some(env),
            _ => return Err(BeaconRejection::NotFound),
        }
    };
    let environment_id = env.as_ref().map_or("", |e| e.id.as_str());

    if !same_host_proof(origin, sec_fetch_site, &identity.host) {
        return Err(BeaconRejection::Forbidden);
    }
    // DB setting recheck: closes the edge push-lag window where a route
    // table still carries the old flag after an opt-out.
    let enabled = db::get_browser_telemetry(&state.pool, &app.id)
        .await
        .map_err(|_| BeaconRejection::Internal)?;
    if !enabled {
        return Ok(BeaconOutcome::Dropped);
    }
    if is_beacon_bot(user_agent) {
        return Ok(BeaconOutcome::Dropped);
    }
    if let Some(env) = &env {
        if !env.public && !env_cookie_admits(state, &app, env, cookie).await {
            return Err(BeaconRejection::Unauthorized);
        }
    }
    // Budgets before the body is trusted: cheap drops above spent
    // nothing, everything below spends.
    let now = now_us();
    let window = hour_bucket(now);
    let prune_before = hour_bucket(now - 3_600_000_000);
    let client_count = db::beacon_budget_hit(
        &state.pool,
        &db::client_subject(&state.config, &app.id, identity.client_ip.as_deref()),
        &window,
        &prune_before,
    )
    .await
    .map_err(|_| BeaconRejection::Internal)?;
    if client_count > BEACON_CLIENT_LIMIT {
        return Err(BeaconRejection::TooMany {
            retry_after_secs: retry_after_secs(now),
        });
    }
    let project_count = db::beacon_budget_hit(
        &state.pool,
        &db::project_subject(&app.id),
        &window,
        &prune_before,
    )
    .await
    .map_err(|_| BeaconRejection::Internal)?;
    if project_count > BEACON_PROJECT_LIMIT {
        return Err(BeaconRejection::TooMany {
            retry_after_secs: retry_after_secs(now),
        });
    }
    if body.len() > BEACON_MAX_BYTES {
        return Err(BeaconRejection::TooLarge);
    }
    let event: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| BeaconRejection::BadJson)?;
    match event.get("type").and_then(|t| t.as_str()) {
        Some("error") => submit_error(state, &app.id, environment_id, &event, user_agent).await,
        Some("pageview") => {
            submit_pageview(
                state,
                &app.id,
                environment_id,
                &event,
                user_agent,
                &identity.host,
                identity.sec_ch_ua_mobile.as_deref(),
                identity.sec_ch_ua.as_deref(),
            )
            .await
        }
        _ => Ok(BeaconOutcome::Dropped),
    }
}

/// Record one `error` beacon: scrubbed/truncated message+stack through
/// [`ingest_browser`] env-scoped, path query-stripped.
async fn submit_error(
    state: &AppState,
    app_id: &str,
    environment_id: &str,
    event: &serde_json::Value,
    user_agent: &str,
) -> Result<BeaconOutcome, BeaconRejection> {
    let message = event
        .get("message")
        .and_then(|m| m.as_str())
        .unwrap_or("unknown error");
    let message = truncate_chars(&scrub_url_query(message), MESSAGE_MAX_CHARS);
    let stack = event
        .get("stack")
        .and_then(|s| s.as_str())
        .unwrap_or_default();
    let stack = truncate_chars(&scrub_url_query(stack), STACK_MAX_CHARS);
    let raw_path = event.get("path").and_then(|p| p.as_str()).unwrap_or("");
    let path = clean_path(raw_path);
    let path = if path.is_empty() { "/" } else { path };
    let beacon = BrowserEvent {
        message,
        stack,
        path: path.to_string(),
        user_agent: user_agent.to_string(),
    };
    let (_, inserted) = ingest_browser(&state.pool, app_id, environment_id, &[beacon])
        .await
        .map_err(|_| BeaconRejection::Internal)?;
    if inserted > 0 && environment_id.is_empty() {
        let now = crate::telemetry::error_alerts::now_ms();
        if let Err(err) = crate::telemetry::error_alerts::record_occurrences(
            &state.pool,
            app_id,
            inserted,
            now,
            now,
            now,
        )
        .await
        {
            tracing::warn!(error = %err, app = %app_id, "error alert record failed");
        }
    }
    Ok(BeaconOutcome::Recorded)
}

/// Record one SPA `pageview` beacon: `spa_path` + browser/os/referrer
/// dims under the existing privacy caps (50 distinct values/hour/kind).
/// Deliberately NOT recorded in those dims: utm, country, device, distinct
/// visitors — initial documents are counted by the access log, and visitors
/// would need stored hashed IPs, against the access log's privacy stance.
/// The separate Void visit-analytics row (production only) also records the
/// classified device/browser and raw user agent for `--by ua`, still with no
/// visitor identity.
#[allow(clippy::too_many_arguments)]
async fn submit_pageview(
    state: &AppState,
    app_id: &str,
    environment_id: &str,
    event: &serde_json::Value,
    user_agent: &str,
    host: &str,
    sec_ch_ua_mobile: Option<&str>,
    sec_ch_ua: Option<&str>,
) -> Result<BeaconOutcome, BeaconRejection> {
    let raw_path = event.get("path").and_then(|p| p.as_str()).unwrap_or("");
    if !raw_path.starts_with('/') {
        return Ok(BeaconOutcome::Dropped);
    }
    let page = clean_path(raw_path);
    let prefix = state.config.state_path_prefix.trim_end_matches('/');
    if page.is_empty()
        || page == prefix
        || page.starts_with(&format!("{prefix}/"))
        || page == "/.well-known/cello/health"
    {
        return Ok(BeaconOutcome::Dropped);
    }
    let referrer_raw = event
        .get("referrer")
        .and_then(|r| r.as_str())
        .filter(|r| !r.is_empty());
    let referrer = ref_source(referrer_raw.unwrap_or_default());
    let (browser, os) = device_classify(user_agent);
    let os = if os.is_empty() { "Other" } else { os };
    let spa_path = truncate_bytes(page, PAGE_PATH_MAX_BYTES);
    let now = now_us();
    let bucket = hour_bucket(now);
    let mut conn = state
        .pool
        .acquire()
        .await
        .map_err(|_| BeaconRejection::Internal)?;
    db::record_hour_dims(
        &mut conn,
        app_id,
        environment_id,
        &bucket,
        &[
            (db::DimKind::SpaPath, spa_path.as_str()),
            (db::DimKind::Browser, browser),
            (db::DimKind::Os, os),
            (db::DimKind::Referrer, referrer.as_str()),
        ],
    )
    .await
    .map_err(|_| BeaconRejection::Internal)?;
    // Void visit analytics counts client navigations (`nav`) on production
    // only, and drops upright monitors like the access-log classifier.
    // The beacon path must already be a document view for the app that day
    // and beacon rows never register new dimension keys (`record_beacon_nav`).
    if environment_id.is_empty() {
        let visit = crate::db::traffic_visit::nav_visit(
            host,
            page,
            referrer_raw.unwrap_or_default(),
            user_agent,
            None,
            sec_ch_ua_mobile,
            sec_ch_ua,
        );
        if visit.bot_group != "monitor" {
            crate::db::traffic_visit::record_beacon_nav(
                &mut conn,
                app_id,
                environment_id,
                &bucket,
                crate::db::traffic::day_of_us(now),
                &visit,
            )
            .await
            .map_err(|_| BeaconRejection::Internal)?;
        }
    }
    Ok(BeaconOutcome::Recorded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_url_queries_but_keeps_stack_lines() {
        let stack = "Error: boom at https://ex.test/app.js?token=secret#frag:1:1\n    at fn (https://ex.test/a.js?x=1:2:3)";
        let scrubbed = scrub_url_query(stack);
        assert!(!scrubbed.contains("secret"), "{scrubbed}");
        assert!(!scrubbed.contains("x=1"), "{scrubbed}");
        assert!(scrubbed.contains('\n'), "lines preserved: {scrubbed}");
        assert!(scrubbed.contains("https://ex.test/app.js"), "{scrubbed}");
        let msg = scrub_url_query("failed /callback?code=abc123 now");
        assert_eq!(msg, "failed /callback now");
        // Any token holding `/` scrubs, including relative paths with
        // no scheme and no leading slash.
        assert_eq!(
            scrub_url_query("went a/b?token=secret and x/y#frag done"),
            "went a/b and x/y done"
        );
    }

    #[test]
    fn truncates_by_chars_not_bytes() {
        let text = "é".repeat(1500);
        assert_eq!(truncate_chars(&text, 1000).chars().count(), 1000);
    }

    #[test]
    fn bot_markers_cover_heads_and_clients() {
        assert!(is_beacon_bot(""));
        assert!(is_beacon_bot("HeadlessChrome/120.0"));
        assert!(is_beacon_bot("Lighthouse/1"));
        assert!(is_beacon_bot("curl/8.0"));
        assert!(is_beacon_bot("python-requests/2"));
        assert!(is_beacon_bot("Googlebot/2.1"));
        assert!(!is_beacon_bot(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/120.0 Safari/537.36"
        ));
    }

    #[test]
    fn same_host_proof_rules() {
        assert!(same_host_proof(
            None,
            Some("same-origin"),
            "app.example.com"
        ));
        assert!(same_host_proof(
            Some("https://app.example.com:8443/page"),
            None,
            "app.example.com"
        ));
        assert!(same_host_proof(
            Some("https://APP.example.com/x"),
            None,
            "app.example.com:443"
        ));
        assert!(!same_host_proof(
            Some("https://evil.example.com/"),
            None,
            "app.example.com"
        ));
        // A userinfo `@` in the authority is never same-host proof,
        // whichever side of it the real host sits on.
        assert!(!same_host_proof(
            Some("https://app.example.com@evil.example.com/"),
            None,
            "app.example.com"
        ));
        assert!(!same_host_proof(
            Some("https://user@app.example.com/"),
            None,
            "app.example.com"
        ));
        assert!(!same_host_proof(
            None,
            Some("cross-site"),
            "app.example.com"
        ));
        assert!(!same_host_proof(None, None, "app.example.com"));
    }

    #[test]
    fn subjects_never_carry_the_raw_ip() {
        let cfg = crate::config::config_for_tests();
        let subject = db::client_subject(&cfg, "app-1", Some("203.0.113.7"));
        assert!(subject.starts_with("beacon-client:app-1:"));
        assert!(!subject.contains("203.0.113.7"), "{subject}");
        assert_eq!(
            db::client_subject(&cfg, "app-1", Some("203.0.113.7")),
            subject,
            "the HMAC is deterministic for one key+app+ip"
        );
        assert_ne!(
            db::client_subject(&cfg, "app-2", Some("203.0.113.7")),
            subject,
            "the app id is associated data: no cross-app subject reuse"
        );
        assert_eq!(
            db::client_subject(&cfg, "app-1", None),
            "beacon-client:app-1:_shared"
        );
        assert_eq!(db::project_subject("app-1"), "beacon-app:app-1");
        // No master key: fail closed to the shared subject, never an
        // unkeyed hash of the IP.
        let mut keyless = crate::config::config_for_tests();
        keyless.master_key = None;
        assert_eq!(
            db::client_subject(&keyless, "app-1", Some("203.0.113.7")),
            "beacon-client:app-1:_shared"
        );
    }
}
