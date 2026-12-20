//! Per-project traffic summary (the console metrics view): totals,
//! status-class splits, latency percentiles, per-hour buckets, top paths
//! and the script-free traffic slice, scoped to one (app, environment).
//!
//! Reused authoritative counters: requests and 5xx come from `app_hour`
//! (`errors` is the 5xx count) and the merged latency histogram from
//! `app_hour_lat` — Noite's fixed log-scale buckets (bucket 0 is `< 1 ms`,
//! bucket `k` is `[2^(k-1), 2^k)` ms), read with the same rank rule as
//! `crate::telemetry::metrics::hourly::percentile`. This module owns only what those
//! counters cannot answer, in additive tables (see the fragment at the
//! end of `schema.metrics.sql`):
//!
//! - `traffic_hour_status`: the 4xx split `app_hour` never kept.
//! - `traffic_path_hour`: top paths with per-path 5xx, on normalized
//!   paths, capped at 200 distinct paths per hour.
//! - `traffic_pageview_hour`: hourly pageview counts per dimension,
//!   capped at 100 keys per (app, environment, day, dim).
//! - `traffic_visitor`: distinct-visitor hashes behind the daily counts
//!   (all-request scope for `Summary.visitors`, pageview scope per
//!   dimension key). Last-seen hour clips visitors on the boundary day.
//! - `traffic_visitor_counter`: maintained distinct counts per visitor
//!   cell plus one whole-day total, so every cap check is a single
//!   primary-key probe. No `COUNT(*)` scan ever runs per incoming hit.
//!
//! Privacy: a visitor hash is HMAC-SHA256 keyed by the instance master
//! key over `{app, environment, UTC day, client IP}` — irreversible
//! without the key, unlinkable across projects and days, and the raw IP
//! is never stored. The IP is only ever Caddy's `client_ip` (resolved
//! against configured trusted proxies), normalized through
//! [`normalize_client_ip`]; loopback, unspecified, malformed or missing
//! identities — and a missing master key — skip the visitor entirely,
//! never a shared fallback bucket that would fake a count of one. No
//! cookies, no raw referrer path/query (host only), no `utm_*` beyond
//! the single bounded `utm_source` value, no query strings on paths.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};

/// Distinct normalized paths kept per (app, environment, hour); the rest
/// fold into `(other)`.
pub const MAX_PATHS_PER_HOUR: i64 = 200;
/// Overflow bucket for path cardinality.
pub const OTHER_PATH: &str = "(other)";
/// Distinct keys kept per (app, environment, day, traffic dim).
pub const MAX_TRAFFIC_KEYS_PER_DIM: i64 = 100;
/// Overflow bucket for traffic-dimension cardinality.
pub const OTHER_KEY: &str = "(other)";
/// Distinct visitor hashes kept per (app, environment, day) in the
/// all-request scope; further visitors still count as requests.
pub const MAX_VISITORS_PER_DAY: i64 = 100_000;
/// Distinct visitor hashes kept per (app, environment, day, dim, key).
pub const MAX_VISITORS_PER_TRAFFIC_KEY: i64 = 10_000;
/// Hard bound on visitor-hash rows per (app, environment, day) across
/// every scope and dimension combined, so a pageview's seven cells can
/// never multiply the per-cell caps into an unbounded table.
pub const MAX_VISITOR_ROWS_PER_DAY: i64 = 100_000;
/// Counter scope holding the whole-day visitor-row total.
pub const VISITOR_TOTAL_SCOPE: &str = "__total__";
/// Longest traffic-dimension key kept, in bytes (pages).
pub const MAX_TRAFFIC_KEY_BYTES: usize = 200;
/// Longest `utm_source` kept, in bytes.
pub const MAX_UTM_BYTES: usize = 64;
/// Marker for an absent or same-host referrer.
pub const DIRECT_REFERRER: &str = "(direct)";
/// Marker for an unknown country.
pub const UNKNOWN_COUNTRY: &str = "(unknown)";
/// Most entries one traffic top list carries.
pub const MAX_TRAFFIC_TOP: usize = 10;

use crate::telemetry::metrics::hourly::{percentile, LAT_BUCKETS};

/// One per-hour point of the metrics view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HourBucket {
    pub hour: i64,
    pub requests: i64,
    pub s4xx: i64,
    pub s5xx: i64,
}

/// One top path of the metrics view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PathStat {
    pub path: String,
    pub requests: i64,
    pub s5xx: i64,
}

/// One top entry of a traffic dimension: key, pageviews, distinct
/// visitors over the window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficEntry {
    pub key: String,
    pub pageviews: i64,
    pub visitors: i64,
}

/// The six per-dimension top lists, each sorted by pageviews descending
/// and capped at [`MAX_TRAFFIC_TOP`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TrafficTop {
    pub page: Vec<TrafficEntry>,
    pub referrer: Vec<TrafficEntry>,
    pub utm_source: Vec<TrafficEntry>,
    pub country: Vec<TrafficEntry>,
    pub device: Vec<TrafficEntry>,
    pub browser: Vec<TrafficEntry>,
}

/// Script-free visitor analytics: the `total` row's pageviews and
/// visitors plus the six top lists. `visitors` sums the daily unique
/// counts of every UTC day the window touches (a visitor active on N
/// days counts N times).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficSummary {
    pub pageviews: i64,
    pub visitors: i64,
    pub top: TrafficTop,
}

/// The console metrics view: totals, latency percentiles and zero-filled
/// per-hour buckets over the window, plus top paths and the traffic
/// slice. `visitors` is the all-request daily-unique sum (same N-days
/// caveat as [`TrafficSummary`]). `p50_ms`/`p95_ms` come from the merged
/// `app_hour_lat` histogram at Noite bucket resolution: the ceiling of
/// the bucket holding the rank.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub requests: i64,
    pub visitors: i64,
    pub s4xx: i64,
    pub s5xx: i64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub buckets: Vec<HourBucket>,
    pub top_paths: Vec<PathStat>,
    pub traffic: TrafficSummary,
}

/// Traffic dimensions in row order; `total` holds the daily totals.
pub const TRAFFIC_DIMS: &[&str] = &[
    "total",
    "page",
    "referrer",
    "utm_source",
    "country",
    "device",
    "browser",
];

fn day_of_ms(now_ms: i64) -> i64 {
    now_ms.div_euclid(86_400_000)
}

/// The UTC day a microsecond stamp belongs to (epoch days).
pub fn day_of_us(ts_us: i64) -> i64 {
    ts_us.div_euclid(86_400_000_000)
}

/// Normalize a verified client IP for hashing: parse it and re-render
/// canonically (compressed lowercase IPv6, IPv4-mapped forms folded to
/// IPv4), so the same address hashes identically however it was
/// written. Apply the same non-visitor exclusions as login throttling.
pub fn normalize_client_ip(client_ip: Option<&str>) -> Option<String> {
    let raw = client_ip?.trim();
    if !crate::api::void_platform::auth::is_visitor_ip(raw) {
        return None;
    }
    Some(
        raw.parse::<std::net::IpAddr>()
            .ok()?
            .to_canonical()
            .to_string(),
    )
}

/// The visitor hash for one verified client IP: HMAC-SHA256 keyed by the
/// instance master key over app, environment and UTC day, so the same
/// person yields unlinkable values across projects, environments and
/// days. `None` when there is no verified identity — the caller then
/// records no visitor at all, never a shared fallback.
pub fn visitor_hash(
    cfg: &crate::config::Config,
    app_id: &str,
    environment_id: &str,
    day: i64,
    client_ip: Option<&str>,
) -> Option<String> {
    let key = cfg.master_key.as_ref()?;
    let ip = normalize_client_ip(client_ip)?;
    Some(visitor_hash_with_key(
        key.as_bytes(),
        app_id,
        environment_id,
        day,
        &ip,
    ))
}

/// HMAC core over an already-normalized IP (see [`normalize_client_ip`]).
fn visitor_hash_with_key(
    key: &[u8],
    app_id: &str,
    environment_id: &str,
    day: i64,
    ip: &str,
) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("hmac accepts any key");
    mac.update(b"traffic-visitor-v1\n");
    mac.update(app_id.as_bytes());
    mac.update(b"\n");
    mac.update(environment_id.as_bytes());
    mac.update(b"\n");
    mac.update(day.to_string().as_bytes());
    mac.update(b"\n");
    mac.update(ip.as_bytes());
    let digest = mac.finalize().into_bytes();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Collapse check: all-digit and UUID segments become `:id`.
fn is_uuid_segment(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if *b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Collapse IDs, email addresses, long opaque segments and credentials in
/// common account flows. Never decode `%2F` into a path separator or retain
/// a query string. Bound the result to 200 bytes.
pub fn normalize_path(raw: &str) -> String {
    const MAX_PATH_LEN: usize = 200;
    let path = raw.split('?').next().unwrap_or("");
    let path = if path.is_empty() { "/" } else { path };
    let mut out = String::with_capacity(path.len().min(MAX_PATH_LEN + 8));
    let mut sensitive = false;
    for (i, seg) in path.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        if !seg.is_empty()
            && (sensitive
                || seg.len() > 48
                || seg.contains('@')
                || seg.contains("%40")
                || seg.bytes().all(|b| b.is_ascii_digit())
                || is_uuid_segment(seg)
                || (seg.len() >= 16 && seg.bytes().all(|b| b.is_ascii_hexdigit())))
        {
            out.push_str(":id");
        } else {
            out.push_str(seg);
        }
        sensitive |= [
            "reset",
            "reset-password",
            "invite",
            "verify",
            "token",
            "magic-link",
        ]
        .iter()
        .any(|name| seg.eq_ignore_ascii_case(name));
        if out.len() >= MAX_PATH_LEN {
            break;
        }
    }
    if out.len() <= MAX_PATH_LEN {
        return out;
    }
    let mut end = MAX_PATH_LEN;
    while !out.is_char_boundary(end) {
        end -= 1;
    }
    out.truncate(end);
    out
}

/// Truncate to `max` bytes at a character boundary.
fn truncate_bytes(mut text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

/// Strip a trailing `:port` off a bare hostname for comparison. Bracketed
/// IPv6 keeps its brackets without the port; anything else passes through.
fn strip_host_port(host: &str) -> &str {
    let host = host.strip_suffix(':').unwrap_or(host);
    if let Some(inner) = host.strip_prefix('[') {
        if let Some(end) = inner.find(']') {
            return &host[..(end + 2).min(host.len())];
        }
        return host;
    }
    match host.rsplit_once(':') {
        Some((bare, port)) if !bare.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) => {
            bare
        }
        _ => host,
    }
}

/// The `Referer` host, or [`DIRECT_REFERRER`] when absent, relative or
/// same-host (port- and case-insensitive). Paths and queries never kept.
pub fn referrer_of(referer: Option<&str>, host: &str) -> String {
    let url = referer.and_then(|s| reqwest::Url::parse(s.trim()).ok());
    let Some(domain) = url
        .as_ref()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .and_then(reqwest::Url::host_str)
        .map(|domain| domain.trim_end_matches('.'))
        .filter(|domain| {
            !domain.is_empty()
                && !domain.eq_ignore_ascii_case(strip_host_port(host).trim_end_matches('.'))
        })
    else {
        return DIRECT_REFERRER.to_string();
    };
    truncate_bytes(domain.to_owned(), MAX_TRAFFIC_KEY_BYTES)
}

/// The first `utm_source` query value, lowercased and truncated, or
/// `None` when absent or empty. Never percent-decoded: visitor-crafted
/// bytes are stored as-is (bounded).
pub fn utm_source_of(path_query: &str) -> Option<String> {
    let query = path_query.split_once('?')?.1;
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if name == "utm_source" && !value.is_empty() {
            return Some(truncate_bytes(value.to_ascii_lowercase(), MAX_UTM_BYTES));
        }
    }
    None
}

/// Uppercase 2-letter country code, or [`UNKNOWN_COUNTRY`] for `XX`,
/// `T1`, missing and malformed values.
pub fn country_of(header: Option<&str>) -> String {
    let Some(raw) = header else {
        return UNKNOWN_COUNTRY.to_string();
    };
    let upper = raw.trim().to_ascii_uppercase();
    if upper.len() == 2
        && upper.bytes().all(|b| b.is_ascii_alphabetic())
        && upper != "XX"
        && upper != "T1"
    {
        return upper;
    }
    UNKNOWN_COUNTRY.to_string()
}

/// `mobile` | `tablet` | `desktop` from a real browser User-Agent.
/// Tablet markers win over phone ones (an Android tablet carries
/// `Android` but no `Mobile`).
pub fn device_of(user_agent: &str) -> &'static str {
    let ua = user_agent.to_ascii_lowercase();
    if ua.contains("ipad")
        || ua.contains("tablet")
        || ua.contains("nexus 7")
        || ua.contains("nexus 9")
        || ua.contains("nexus 10")
        || ua.contains("sm-t")
        || ua.contains("kindle")
        || ua.contains("silk")
        || ua.contains("playbook")
    {
        return "tablet";
    }
    if ua.contains("mobile")
        || ua.contains("iphone")
        || ua.contains("ipod")
        || ua.contains("android")
        || ua.contains("phone")
        || ua.contains("blackberry")
        || ua.contains("iemobile")
        || ua.contains("opera mini")
        || ua.contains("opera mobi")
        || ua.contains("windows phone")
        || ua.contains("fennec")
    {
        return "mobile";
    }
    "desktop"
}

/// `Chrome` | `Safari` | `Firefox` | `Edge` | `Opera` | `Samsung` |
/// `Other`. Order matters: Edge, Opera and Samsung UAs all embed
/// Chrome's token, and Chrome's embeds Safari's.
pub fn browser_of(user_agent: &str) -> &'static str {
    let ua = user_agent.to_ascii_lowercase();
    if ua.contains("edg/") || ua.contains("edge/") || ua.contains("edgios") || ua.contains("edga") {
        return "Edge";
    }
    if ua.contains("opr/") || ua.contains("opera") {
        return "Opera";
    }
    if ua.contains("samsungbrowser") {
        return "Samsung";
    }
    if ua.contains("chrome/") || ua.contains("crios") {
        return "Chrome";
    }
    if ua.contains("firefox/") || ua.contains("fxios") {
        return "Firefox";
    }
    if ua.contains("safari/") {
        return "Safari";
    }
    "Other"
}

/// Substrings marking a bot or a non-browser fetch, matched
/// case-insensitively against the whole User-Agent; an empty UA is a bot.
const BOT_MARKERS: &[&str] = &[
    "bot",
    "crawl",
    "spider",
    "slurp",
    "headless",
    "lighthouse",
    "preview",
    "curl",
    "wget",
    "python-requests",
    "go-http-client",
    "httpclient",
];

/// `true` for bots and non-browser fetches; an empty or missing UA too.
pub fn is_bot_ua(user_agent: Option<&str>) -> bool {
    let Some(ua) = user_agent else {
        return true;
    };
    if ua.is_empty() {
        return true;
    }
    let lower = ua.to_ascii_lowercase();
    BOT_MARKERS.iter().any(|m| lower.contains(m))
}

/// Whether the navigation headers mark a document load: an explicit
/// `Sec-Fetch-Dest: document`, or no fetch metadata with an HTML `Accept`.
fn is_document(dest: Option<&str>, accept: Option<&str>) -> bool {
    if dest == Some("document") {
        return true;
    }
    if dest.is_some() {
        return false;
    }
    accept.is_some_and(|a| a.contains("text/html"))
}

/// One script-free pageview's dimensions, built by [`classify_pageview`]
/// from the headers the edge already logged. Nothing here is raw user
/// input beyond a bounded, classified key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageviewDims {
    /// Query-less request path, truncated to [`MAX_TRAFFIC_KEY_BYTES`].
    pub page: String,
    /// `Referer` host, or [`DIRECT_REFERRER`].
    pub referrer: String,
    /// Lowercased `utm_source`, or `None` when absent or empty.
    pub utm_source: Option<String>,
    /// Uppercase 2-letter country, or [`UNKNOWN_COUNTRY`].
    pub country: String,
    /// `mobile` | `tablet` | `desktop`.
    pub device: String,
    /// `Chrome` | `Safari` | `Firefox` | `Edge` | `Opera` | `Samsung` |
    /// `Other`.
    pub browser: String,
}

/// Classify one logged request as a pageview: a GET document navigation
/// with a 2xx status, on a real app path, from a non-bot client. The
/// Caddy access line carries every input, so classification and the
/// status check happen together here.
#[allow(clippy::too_many_arguments)]
pub fn classify_pageview(
    method: &str,
    path_query: &str,
    host: &str,
    status: i64,
    sec_fetch_dest: Option<&str>,
    accept: Option<&str>,
    referer: Option<&str>,
    user_agent: Option<&str>,
    country: Option<&str>,
) -> Option<PageviewDims> {
    if method != "GET" {
        return None;
    }
    if !(200..300).contains(&status) {
        return None;
    }
    let path = path_query.split('?').next().unwrap_or("");
    if path == "/.well-known/cello/health" {
        return None;
    }
    if !is_document(sec_fetch_dest, accept) {
        return None;
    }
    if is_bot_ua(user_agent) {
        return None;
    }
    let ua = user_agent.unwrap_or("");
    Some(PageviewDims {
        page: normalize_path(path),
        referrer: referrer_of(referer, host),
        utm_source: utm_source_of(path_query),
        country: country_of(country),
        device: device_of(ua).to_string(),
        browser: browser_of(ua).to_string(),
    })
}

/// Fold each `(dim, key)` into `(other)` when the (app, environment, day,
/// dim) cell already keeps [`MAX_TRAFFIC_KEYS_PER_DIM`] distinct keys and
/// this one is new that day. One bulk read decides every dimension at
/// once (a values list probed against the day's hourly rows), so a
/// pageview costs one round-trip here, not two per dimension. Runs inside
/// the caller's transaction.
async fn capped_traffic_keys<'a>(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    day: i64,
    rows: &[(&'a str, &'a str)],
) -> sqlx::Result<Vec<&'a str>> {
    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new("WITH incoming(idx, dim, key) AS (");
    qb.push_values(rows.iter().enumerate(), |mut b, (idx, row)| {
        b.push_bind(idx as i64).push_bind(row.0).push_bind(row.1);
    });
    qb.push(
        ") SELECT CASE WHEN EXISTS(SELECT 1 FROM metrics.traffic_pageview_hour t \
           WHERE t.app_id = ",
    )
    .push_bind(app_id)
    .push(" AND t.environment_id = ")
    .push_bind(environment_id)
    .push(" AND t.day = ")
    .push_bind(day)
    .push(
        " AND t.dim = i.dim AND t.key = i.key) THEN 0 ELSE \
         (SELECT COUNT(DISTINCT t.key) FROM metrics.traffic_pageview_hour t \
           WHERE t.app_id = ",
    )
    .push_bind(app_id)
    .push(" AND t.environment_id = ")
    .push_bind(environment_id)
    .push(" AND t.day = ")
    .push_bind(day)
    .push(
        " AND t.dim = i.dim) END \
         FROM incoming i ORDER BY i.idx",
    );
    let counts = qb.build_query_scalar::<i64>().fetch_all(&mut *conn).await?;
    Ok(rows
        .iter()
        .zip(counts)
        .map(|(&(_, key), distinct)| {
            if distinct >= MAX_TRAFFIC_KEYS_PER_DIM {
                OTHER_KEY
            } else {
                key
            }
        })
        .collect())
}

/// Upsert one visitor hash into every cell of `cells` (each a
/// `(scope, dim, key)` triple) in at most three bulk statements: one
/// classification read over a values list (already-seen rows, per-cell
/// maintained counters and the whole-day total), one multi-row visitor
/// upsert, and one multi-row counter upsert for the rows that actually
/// landed. New rows respect the per-cell distinct cap and the shared
/// [`MAX_VISITOR_ROWS_PER_DAY`] budget, spent in cell order; seen rows
/// always upsert so `last_seen_hour` advances to
/// `MAX(existing, incoming)` — a duplicate or late arrival in a later
/// hour counts in that hour's window, and an out-of-order arrival in an
/// earlier hour never moves it backwards. Counters advance only for
/// fresh rows, inside the caller's transaction, so a retried line cannot
/// double count. Runs inside the caller's transaction.
async fn upsert_visitors(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    day: i64,
    bucket_hour: &str,
    hash: &str,
    cells: &[(&str, &str, &str)],
) -> sqlx::Result<()> {
    if cells.is_empty() {
        return Ok(());
    }
    let mut qb =
        sqlx::QueryBuilder::<sqlx::Sqlite>::new("WITH incoming(idx, scope, dim, key) AS (");
    qb.push_values(cells.iter().enumerate(), |mut b, (idx, cell)| {
        b.push_bind(idx as i64)
            .push_bind(cell.0)
            .push_bind(cell.1)
            .push_bind(cell.2);
    });
    qb.push(
        ") SELECT \
         EXISTS(SELECT 1 FROM metrics.traffic_visitor v \
           WHERE v.app_id = ",
    )
    .push_bind(app_id)
    .push(" AND v.environment_id = ")
    .push_bind(environment_id)
    .push(" AND v.day = ")
    .push_bind(day)
    .push(
        " AND v.scope = i.scope AND v.dim = i.dim AND v.key = i.key \
           AND v.visitor_hash = ",
    )
    .push_bind(hash)
    .push(
        "), COALESCE((SELECT c.n FROM metrics.traffic_visitor_counter c \
           WHERE c.app_id = ",
    )
    .push_bind(app_id)
    .push(" AND c.environment_id = ")
    .push_bind(environment_id)
    .push(" AND c.day = ")
    .push_bind(day)
    .push(
        " AND c.scope = i.scope AND c.dim = i.dim AND c.key = i.key), 0), \
         COALESCE((SELECT t.n FROM metrics.traffic_visitor_counter t \
           WHERE t.app_id = ",
    )
    .push_bind(app_id)
    .push(" AND t.environment_id = ")
    .push_bind(environment_id)
    .push(" AND t.day = ")
    .push_bind(day)
    .push(" AND t.scope = ")
    .push_bind(VISITOR_TOTAL_SCOPE)
    .push(
        " AND t.dim = '' AND t.key = ''), 0) \
         FROM incoming i ORDER BY i.idx",
    );
    let found = qb
        .build_query_as::<(i64, i64, i64)>()
        .fetch_all(&mut *conn)
        .await?;
    let mut budget = found.first().map_or(0, |r| r.2);
    let mut keep: Vec<usize> = Vec::with_capacity(cells.len());
    let mut fresh: Vec<usize> = Vec::new();
    for (idx, (seen, cell_n, _)) in found.into_iter().enumerate() {
        let cell = cells[idx];
        if seen != 0 {
            keep.push(idx);
            continue;
        }
        let cap = if cell.0 == "request" {
            MAX_VISITORS_PER_DAY
        } else {
            MAX_VISITORS_PER_TRAFFIC_KEY
        };
        if cell_n >= cap || budget >= MAX_VISITOR_ROWS_PER_DAY {
            continue;
        }
        budget += 1;
        keep.push(idx);
        fresh.push(idx);
    }
    if !keep.is_empty() {
        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "INSERT INTO metrics.traffic_visitor \
             (app_id, environment_id, day, scope, dim, key, visitor_hash, last_seen_hour) ",
        );
        qb.push_values(keep.iter(), |mut b, idx| {
            let cell = cells[*idx];
            b.push_bind(app_id)
                .push_bind(environment_id)
                .push_bind(day)
                .push_bind(cell.0)
                .push_bind(cell.1)
                .push_bind(cell.2)
                .push_bind(hash)
                .push_bind(bucket_hour);
        });
        qb.push(
            " ON CONFLICT(app_id, environment_id, day, scope, dim, key, visitor_hash) \
             DO UPDATE SET last_seen_hour = excluded.last_seen_hour \
             WHERE last_seen_hour < excluded.last_seen_hour",
        );
        qb.build().execute(&mut *conn).await?;
    }
    if !fresh.is_empty() {
        let mut counter_rows: Vec<(&str, &str, &str, i64)> = fresh
            .iter()
            .map(|idx| {
                let cell = cells[*idx];
                (cell.0, cell.1, cell.2, 1)
            })
            .collect();
        counter_rows.push((VISITOR_TOTAL_SCOPE, "", "", fresh.len() as i64));
        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "INSERT INTO metrics.traffic_visitor_counter \
             (app_id, environment_id, day, scope, dim, key, n) ",
        );
        qb.push_values(counter_rows.iter(), |mut b, row| {
            b.push_bind(app_id)
                .push_bind(environment_id)
                .push_bind(day)
                .push_bind(row.0)
                .push_bind(row.1)
                .push_bind(row.2)
                .push_bind(row.3);
        });
        qb.push(
            " ON CONFLICT(app_id, environment_id, day, scope, dim, key) \
             DO UPDATE SET n = n + excluded.n",
        );
        qb.build().execute(&mut *conn).await?;
    }
    Ok(())
}

/// Fold one served request into the traffic tables, inside the caller's
/// transaction: the 4xx split, the top-path row and the all-request
/// visitor hash. The request total and 5xx stay in `app_hour`. `path`
/// is already normalized ([`normalize_path`]); `visitor` is a
/// [`visitor_hash`] result, `None` when no verified identity exists.
#[allow(clippy::too_many_arguments)]
pub async fn record_served(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    bucket_hour: &str,
    day: i64,
    status: i64,
    path: &str,
    visitor: Option<&str>,
) -> sqlx::Result<()> {
    if (400..500).contains(&status) {
        sqlx::query(
            "INSERT INTO metrics.traffic_hour_status \
             (app_id, environment_id, bucket_hour, s4xx) VALUES (?, ?, ?, 1) \
             ON CONFLICT(app_id, environment_id, bucket_hour) \
             DO UPDATE SET s4xx = s4xx + 1",
        )
        .bind(app_id)
        .bind(environment_id)
        .bind(bucket_hour)
        .execute(&mut *conn)
        .await?;
    }
    // Path cardinality, decided in one read: an existing path always
    // fits; a new one folds into (other) once the hour keeps
    // MAX_PATHS_PER_HOUR distinct.
    let distinct: i64 = sqlx::query_scalar(
        "SELECT CASE WHEN EXISTS(SELECT 1 FROM metrics.traffic_path_hour \
         WHERE app_id = ?1 AND environment_id = ?2 AND bucket_hour = ?3 AND path = ?4) \
         THEN 0 ELSE (SELECT COUNT(*) FROM metrics.traffic_path_hour \
         WHERE app_id = ?1 AND environment_id = ?2 AND bucket_hour = ?3) END",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(bucket_hour)
    .bind(path)
    .fetch_one(&mut *conn)
    .await?;
    let path_key = if distinct < MAX_PATHS_PER_HOUR {
        path
    } else {
        OTHER_PATH
    };
    let s5xx = i64::from(status >= 500);
    sqlx::query(
        "INSERT INTO metrics.traffic_path_hour \
         (app_id, environment_id, bucket_hour, path, requests, s5xx) \
         VALUES (?, ?, ?, ?, 1, ?) \
         ON CONFLICT(app_id, environment_id, bucket_hour, path) \
         DO UPDATE SET requests = requests + 1, s5xx = s5xx + excluded.s5xx",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(bucket_hour)
    .bind(path_key)
    .bind(s5xx)
    .execute(&mut *conn)
    .await?;
    if let Some(hash) = visitor {
        upsert_visitors(
            conn,
            app_id,
            environment_id,
            day,
            bucket_hour,
            hash,
            &[("request", "", "")],
        )
        .await?;
    }
    Ok(())
}

/// Fold one pageview into `traffic_pageview_hour` and its visitor hashes,
/// inside the caller's transaction: one bulk cap read, one multi-row
/// pageview upsert and one bulk visitor upsert. `utm_source` absent
/// records no utm row.
pub async fn record_pageview(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    bucket_hour: &str,
    day: i64,
    dims: &PageviewDims,
    visitor: Option<&str>,
) -> sqlx::Result<()> {
    let mut rows: Vec<(&str, &str)> = Vec::with_capacity(7);
    rows.push(("total", ""));
    rows.push(("page", dims.page.as_str()));
    rows.push(("referrer", dims.referrer.as_str()));
    if let Some(utm) = &dims.utm_source {
        rows.push(("utm_source", utm.as_str()));
    }
    rows.push(("country", dims.country.as_str()));
    rows.push(("device", dims.device.as_str()));
    rows.push(("browser", dims.browser.as_str()));
    let capped = capped_traffic_keys(conn, app_id, environment_id, day, &rows).await?;
    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "INSERT INTO metrics.traffic_pageview_hour \
         (app_id, environment_id, day, bucket_hour, dim, key, pageviews) ",
    );
    qb.push_values(capped.iter().zip(rows.iter()), |mut b, (key, row)| {
        b.push_bind(app_id)
            .push_bind(environment_id)
            .push_bind(day)
            .push_bind(bucket_hour)
            .push_bind(row.0)
            .push_bind(*key)
            .push_bind(1_i64);
    });
    qb.push(
        " ON CONFLICT(app_id, environment_id, bucket_hour, dim, key) \
         DO UPDATE SET pageviews = pageviews + 1",
    );
    qb.build().execute(&mut *conn).await?;
    if let Some(hash) = visitor {
        let cells: Vec<(&str, &str, &str)> = capped
            .iter()
            .zip(rows.iter())
            .map(|(key, row)| ("pageview", row.0, *key))
            .collect();
        upsert_visitors(conn, app_id, environment_id, day, bucket_hour, hash, &cells).await?;
    }
    Ok(())
}

fn hour_stamp(hour_ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(hour_ms)
        .map(|d| d.format("%Y-%m-%dT%H:00:00Z").to_string())
        .unwrap_or_default()
}

/// The traffic slice over the window: pageviews from
/// `traffic_pageview_hour` at `bucket_hour >= since_hour` (the same hour
/// window as requests, so the boundary day contributes only its
/// in-window hours) plus the top [`MAX_TRAFFIC_TOP`] keys per dimension,
/// by pageviews desc. Visitors clip the same way: whole days sum the
/// maintained `traffic_visitor_counter`, only the boundary day counts
/// visitor rows by `last_seen_hour >= since_hour`.
async fn traffic_summary(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    first_day: i64,
    last_day: i64,
    since_hour: &str,
) -> anyhow::Result<TrafficSummary> {
    let page_rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT dim, key, SUM(pageviews) FROM metrics.traffic_pageview_hour \
         WHERE app_id = ? AND environment_id = ? AND bucket_hour >= ? \
         GROUP BY dim, key",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(since_hour)
    .fetch_all(&mut *conn)
    .await?;
    let visitor_rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT dim, key, SUM(n) FROM (\
         SELECT dim, key, n FROM metrics.traffic_visitor_counter \
         WHERE app_id = ? AND environment_id = ? AND scope = 'pageview' \
           AND day > ? AND day <= ? \
         UNION ALL \
         SELECT dim, key, COUNT(*) FROM metrics.traffic_visitor \
         WHERE app_id = ? AND environment_id = ? AND scope = 'pageview' \
           AND day = ? AND last_seen_hour >= ? \
         GROUP BY dim, key) \
         GROUP BY dim, key",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(first_day)
    .bind(last_day)
    .bind(app_id)
    .bind(environment_id)
    .bind(first_day)
    .bind(since_hour)
    .fetch_all(&mut *conn)
    .await?;
    let mut visitors_by_key: std::collections::HashMap<(String, String), i64> = visitor_rows
        .into_iter()
        .map(|(d, k, n)| ((d, k), n))
        .collect();
    let mut totals = (0i64, 0i64);
    let mut by_dim: std::collections::HashMap<String, Vec<TrafficEntry>> =
        std::collections::HashMap::new();
    for (dim, key, pageviews) in page_rows {
        let visitors = visitors_by_key
            .remove(&(dim.clone(), key.clone()))
            .unwrap_or(0);
        if dim == "total" {
            totals.0 += pageviews;
            totals.1 += visitors;
        } else if TRAFFIC_DIMS.contains(&dim.as_str()) {
            by_dim.entry(dim).or_default().push(TrafficEntry {
                key,
                pageviews,
                visitors,
            });
        }
    }
    let mut take = |dim: &str| {
        let mut entries = by_dim.remove(dim).unwrap_or_default();
        entries.sort_by(|a, b| {
            b.pageviews
                .cmp(&a.pageviews)
                .then_with(|| a.key.cmp(&b.key))
        });
        entries.truncate(MAX_TRAFFIC_TOP);
        entries
    };
    Ok(TrafficSummary {
        pageviews: totals.0,
        visitors: totals.1,
        top: TrafficTop {
            page: take("page"),
            referrer: take("referrer"),
            utm_source: take("utm_source"),
            country: take("country"),
            device: take("device"),
            browser: take("browser"),
        },
    })
}

/// Read the metrics view for one (app, environment) over `hours` ∈
/// {24, 168, 720} ending now. See [`Summary`] for the shape and the
/// daily-unique caveat.
pub async fn summary(
    pool: &SqlitePool,
    app_id: &str,
    environment_id: &str,
    hours: i64,
) -> anyhow::Result<Summary> {
    anyhow::ensure!(
        matches!(hours, 24 | 168 | 720),
        "metrics window must be 24, 168 or 720 hours"
    );
    let now_ms = Utc::now().timestamp_millis();
    let window_ms = hours * 3_600_000;
    let since_ms = now_ms - window_ms;
    let since_hour_ms = since_ms.div_euclid(3_600_000) * 3_600_000;
    let since_hour = hour_stamp(since_hour_ms);
    // Keep counters, paths and unique visitors on the same snapshot.
    let mut tx = pool.begin().await?;

    // Totals + per-hour requests/5xx from the authoritative app_hour.
    let hour_rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT bucket_hour, SUM(requests), SUM(errors) FROM metrics.app_hour \
         WHERE app_id = ?1 AND environment_id = ?2 AND bucket_hour >= ?3 \
         GROUP BY bucket_hour",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(&since_hour)
    .fetch_all(&mut *tx)
    .await?;
    let mut requests = 0i64;
    let mut s5xx = 0i64;
    let mut by_hour: std::collections::HashMap<String, (i64, i64, i64)> =
        std::collections::HashMap::new();
    for (hour, req, err) in hour_rows {
        requests += req;
        s5xx += err;
        let e = by_hour.entry(hour).or_insert((0, 0, 0));
        e.0 += req;
        e.2 += err;
    }
    // 4xx totals + per-hour, from the additive status table.
    let s4_rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT bucket_hour, SUM(s4xx) FROM metrics.traffic_hour_status \
         WHERE app_id = ?1 AND environment_id = ?2 AND bucket_hour >= ?3 \
         GROUP BY bucket_hour",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(&since_hour)
    .fetch_all(&mut *tx)
    .await?;
    let mut s4xx = 0i64;
    for (hour, n) in s4_rows {
        s4xx += n;
        by_hour.entry(hour).or_insert((0, 0, 0)).1 += n;
    }
    let mut buckets = Vec::with_capacity(hours as usize + 1);
    let last_hour_ms = now_ms.div_euclid(3_600_000) * 3_600_000;
    let mut hour_ms = since_hour_ms;
    while hour_ms <= last_hour_ms {
        let (req, e4, e5) = by_hour
            .get(&hour_stamp(hour_ms))
            .copied()
            .unwrap_or((0, 0, 0));
        buckets.push(HourBucket {
            hour: hour_ms,
            requests: req,
            s4xx: e4,
            s5xx: e5,
        });
        hour_ms += 3_600_000;
    }

    // Merged latency histogram over the window.
    let lat_rows: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT bucket, SUM(n) FROM metrics.app_hour_lat \
         WHERE app_id = ?1 AND environment_id = ?2 AND bucket_hour >= ?3 \
         GROUP BY bucket",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(&since_hour)
    .fetch_all(&mut *tx)
    .await?;
    let mut merged = [0i64; LAT_BUCKETS];
    for (bucket, n) in lat_rows {
        if let Some(slot) = usize::try_from(bucket).ok().and_then(|b| merged.get_mut(b)) {
            *slot = n;
        }
    }

    // All-request daily uniques over the window, clipped to the same
    // hour window as requests: whole days inside the window sum the
    // maintained counters, and only the boundary day (first_day) is
    // counted from visitor rows by last_seen_hour, so a visitor active
    // only before `since_hour` on that day never leaks in. A visitor
    // active on N days counts N times (see Summary).
    let first_day = day_of_ms(since_ms);
    let last_day = day_of_ms(now_ms);
    let (visitors,): (i64,) = sqlx::query_as(
        "SELECT COALESCE((SELECT SUM(n) FROM metrics.traffic_visitor_counter \
         WHERE app_id = ? AND environment_id = ? AND scope = 'request' \
           AND day > ? AND day <= ?), 0) \
         + (SELECT COUNT(*) FROM metrics.traffic_visitor \
         WHERE app_id = ? AND environment_id = ? AND scope = 'request' \
           AND day = ? AND last_seen_hour >= ?)",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(first_day)
    .bind(last_day)
    .bind(app_id)
    .bind(environment_id)
    .bind(first_day)
    .bind(&since_hour)
    .fetch_one(&mut *tx)
    .await?;

    let path_rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT path, SUM(requests), SUM(s5xx) FROM metrics.traffic_path_hour \
         WHERE app_id = ?1 AND environment_id = ?2 AND bucket_hour >= ?3 \
         GROUP BY path ORDER BY SUM(requests) DESC, path ASC LIMIT 20",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(&since_hour)
    .fetch_all(&mut *tx)
    .await?;
    let top_paths = path_rows
        .into_iter()
        .map(|(path, requests, s5xx)| PathStat {
            path,
            requests,
            s5xx,
        })
        .collect();

    let traffic = traffic_summary(
        &mut tx,
        app_id,
        environment_id,
        first_day,
        last_day,
        &since_hour,
    )
    .await?;
    tx.commit().await?;
    Ok(Summary {
        requests,
        visitors,
        s4xx,
        s5xx,
        p50_ms: percentile(&merged, 0.5) as u64,
        p95_ms: percentile(&merged, 0.95) as u64,
        buckets,
        top_paths,
        traffic,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dims() -> PageviewDims {
        PageviewDims {
            page: "/pricing".to_string(),
            referrer: "google.com".to_string(),
            utm_source: Some("spring".to_string()),
            country: "DE".to_string(),
            device: "desktop".to_string(),
            browser: "Chrome".to_string(),
        }
    }

    #[test]
    fn normalize_path_collapses_and_strips_query() {
        assert_eq!(normalize_path("/users/42/posts/"), "/users/:id/posts/");
        assert_eq!(
            normalize_path("/u/550e8400-e29b-41d4-a716-446655440000?x=1"),
            "/u/:id"
        );
        assert_eq!(normalize_path(""), "/");
        assert_eq!(normalize_path("/a%2Fb/12"), "/a%2Fb/:id");
        assert_eq!(normalize_path("/invite/private-code"), "/invite/:id");
        assert_eq!(normalize_path("/users/a%40example.com"), "/users/:id");
        assert_eq!(normalize_path(&format!("/{}", "a".repeat(300))), "/:id");
        let long = "/about".repeat(50);
        assert_eq!(normalize_path(&long).len(), MAX_TRAFFIC_KEY_BYTES);
    }

    #[test]
    fn utm_country_referrer_edges() {
        assert_eq!(
            utm_source_of("/p?utm_source=Spring&x=1").as_deref(),
            Some("spring")
        );
        assert_eq!(utm_source_of("/p?utm_source="), None);
        assert_eq!(utm_source_of("/p"), None);
        assert_eq!(country_of(Some("de")), "DE");
        assert_eq!(country_of(Some("XX")), UNKNOWN_COUNTRY);
        assert_eq!(country_of(Some("T1")), UNKNOWN_COUNTRY);
        assert_eq!(country_of(None), UNKNOWN_COUNTRY);
        assert_eq!(
            referrer_of(
                Some("https://user:pass@Example.com:8443/path?q=1"),
                "blog.example"
            ),
            "example.com"
        );
        assert_eq!(
            referrer_of(Some("https://blog.example/x"), "blog.example:8443"),
            DIRECT_REFERRER
        );
        assert_eq!(referrer_of(None, "blog.example"), DIRECT_REFERRER);
        assert_eq!(referrer_of(Some("/local"), "blog.example"), DIRECT_REFERRER);
        assert_eq!(referrer_of(Some("bogus"), "blog.example"), DIRECT_REFERRER);
        assert_eq!(
            referrer_of(Some("https://example.com:8443:8080/a"), "blog.example"),
            DIRECT_REFERRER
        );
    }

    #[test]
    fn browser_and_device_order() {
        let edge = "Mozilla/5.0 Chrome/131.0 Safari/537.36 Edg/131.0";
        assert_eq!(browser_of(edge), "Edge");
        assert_eq!(device_of("Mozilla Android Mobile"), "mobile");
        assert_eq!(device_of("Mozilla iPad Tablet"), "tablet");
        assert_eq!(device_of("Mozilla/5.0 (Macintosh)"), "desktop");
    }

    #[test]
    fn classify_pageview_gates() {
        let ua = Some("Mozilla/5.0 Chrome/131.0 Safari/537.36");
        let ok = classify_pageview(
            "GET",
            "/pricing/123?utm_source=Spring",
            "blog.example",
            200,
            Some("document"),
            None,
            Some("https://google.com/search"),
            ua,
            Some("de"),
        )
        .expect("document GET 2xx from a browser");
        assert_eq!(ok.page, "/pricing/:id");
        assert_eq!(ok.utm_source.as_deref(), Some("spring"));
        assert_eq!(ok.country, "DE");
        for (method, status, dest, agent) in [
            ("POST", 200, Some("document"), ua),
            ("GET", 301, Some("document"), ua),
            ("GET", 200, Some("image"), ua),
            ("GET", 200, Some("document"), Some("curl/8.0")),
            ("GET", 200, Some("document"), None),
        ] {
            assert!(
                classify_pageview(
                    method,
                    "/x",
                    "blog.example",
                    status,
                    dest,
                    None,
                    None,
                    agent,
                    None
                )
                .is_none(),
                "{method} {status} {dest:?} {agent:?} must not classify"
            );
        }
        assert!(classify_pageview(
            "GET",
            "/.well-known/cello/health",
            "blog.example",
            200,
            Some("document"),
            None,
            None,
            ua,
            None
        )
        .is_none());
        // No fetch metadata: an HTML Accept still marks a document.
        assert!(classify_pageview(
            "GET",
            "/x",
            "blog.example",
            200,
            None,
            Some("text/html"),
            None,
            ua,
            None
        )
        .is_some());
    }

    #[test]
    fn visitor_hash_is_project_and_day_scoped() {
        let key = [7u8; 32];
        let ip = normalize_client_ip(Some("203.0.113.9")).expect("v4");
        let a = visitor_hash_with_key(&key, "app-1", "", 20_000, &ip);
        assert_eq!(a, visitor_hash_with_key(&key, "app-1", "", 20_000, &ip));
        assert_ne!(a, visitor_hash_with_key(&key, "app-2", "", 20_000, &ip));
        assert_ne!(a, visitor_hash_with_key(&key, "app-1", "", 20_001, &ip));
        assert_ne!(
            a,
            visitor_hash_with_key(&key, "app-1", "env-1", 20_000, &ip)
        );
        assert!(!a.contains("203.0.113.9"), "raw IP never in the hash value");
    }

    #[test]
    fn normalize_client_ip_canonicalizes_and_rejects_local() {
        assert_eq!(
            normalize_client_ip(Some("2001:0DB8:0000:0000:0000:0000:0000:0001")),
            normalize_client_ip(Some("2001:db8::1"))
        );
        assert_eq!(
            normalize_client_ip(Some("::ffff:203.0.113.9")),
            normalize_client_ip(Some("203.0.113.9"))
        );
        for rejected in [
            None,
            Some(""),
            Some("127.0.0.1"),
            Some("::1"),
            Some("::ffff:127.0.0.1"),
            Some("::ffff:10.1.2.3"),
            Some("169.254.1.2"),
            Some("fd00::1"),
            Some("fe80::1"),
            Some("0.0.0.0"),
            Some("not-an-ip"),
        ] {
            assert_eq!(
                normalize_client_ip(rejected),
                None,
                "{rejected:?} carries no identity"
            );
        }
    }

    #[test]
    fn visitor_hash_skips_missing_and_loopback_identity() {
        let cfg = crate::config::config_for_tests();
        for ip in [
            None,
            Some(""),
            Some("127.0.0.1"),
            Some("::1"),
            Some("garbage"),
        ] {
            assert_eq!(
                visitor_hash(&cfg, "app-1", "", 20_000, ip),
                None,
                "{ip:?} must never become a visitor"
            );
        }
        assert!(
            visitor_hash(&cfg, "app-1", "", 20_000, Some("2001:db8::1")).is_some(),
            "a verified public client_ip hashes"
        );
    }

    /// End-to-end on the attached metrics DB: served rows feed the
    /// status split, top paths and visitor counts; pageviews feed the
    /// traffic slice; reruns do not double-count visitors; another
    /// environment's rows never leak in.
    #[tokio::test]
    async fn summary_reads_recorded_traffic_scoped() {
        let db = crate::db::metrics::tests::FileDb::new().await;
        let pool = &db.pool;
        let now_ms = Utc::now().timestamp_millis();
        let hour_ms = now_ms.div_euclid(3_600_000) * 3_600_000;
        let hour1 = hour_stamp(hour_ms);
        let day = day_of_ms(now_ms);
        let mut conn = pool.acquire().await.expect("conn");
        sqlx::query(
            "INSERT INTO metrics.app_hour \
             (app_id, environment_id, bucket_hour, requests, errors) \
             VALUES ('app-1', '', ?1, 3, 1)",
        )
        .bind(&hour1)
        .execute(&mut *conn)
        .await
        .expect("app_hour");
        sqlx::query(
            "INSERT INTO metrics.app_hour_lat \
             (app_id, environment_id, bucket_hour, bucket, n) VALUES \
             ('app-1', '', ?1, 6, 2), ('app-1', '', ?1, 10, 1)",
        )
        .bind(&hour1)
        .execute(&mut *conn)
        .await
        .expect("lat");
        record_served(
            &mut conn,
            "app-1",
            "",
            &hour1,
            day,
            200,
            "/pricing",
            Some("hash-a"),
        )
        .await
        .expect("served");
        record_served(
            &mut conn,
            "app-1",
            "",
            &hour1,
            day,
            200,
            "/pricing",
            Some("hash-a"),
        )
        .await
        .expect("served again");
        record_served(
            &mut conn,
            "app-1",
            "",
            &hour1,
            day,
            404,
            "/gone",
            Some("hash-b"),
        )
        .await
        .expect("served 404");
        record_served(
            &mut conn,
            "app-1",
            "env-9",
            &hour1,
            day,
            404,
            "/gone",
            Some("hash-a"),
        )
        .await
        .expect("other env");
        record_pageview(&mut conn, "app-1", "", &hour1, day, &dims(), Some("hash-a"))
            .await
            .expect("pageview");
        // A rerun of the same pageview (new transaction) adds pageviews
        // but never a second distinct visitor.
        record_pageview(&mut conn, "app-1", "", &hour1, day, &dims(), Some("hash-a"))
            .await
            .expect("pageview rerun");
        record_pageview(&mut conn, "app-1", "", &hour1, day, &dims(), None)
            .await
            .expect("pageview without identity");
        drop(conn);

        let s = summary(pool, "app-1", "", 24).await.expect("summary");
        assert_eq!(s.requests, 3);
        assert_eq!(s.s5xx, 1);
        assert_eq!(s.s4xx, 1, "the env-9 404 stays in its own scope");
        assert_eq!(s.visitors, 2);
        assert_eq!(s.p50_ms, 64);
        assert_eq!(s.p95_ms, 1024);
        assert_eq!(s.buckets.len(), 25);
        let current = s.buckets.last().expect("current bucket");
        assert_eq!((current.requests, current.s4xx, current.s5xx), (3, 1, 1));
        assert_eq!(
            s.top_paths,
            vec![
                PathStat {
                    path: "/pricing".to_string(),
                    requests: 2,
                    s5xx: 0
                },
                PathStat {
                    path: "/gone".to_string(),
                    requests: 1,
                    s5xx: 0
                },
            ]
        );
        assert_eq!(s.traffic.pageviews, 3);
        assert_eq!(
            s.traffic.visitors, 1,
            "reruns and identity-less pageviews add no visitor"
        );
        assert_eq!(s.traffic.top.browser.len(), 1);
        assert_eq!(s.traffic.top.browser[0].key, "Chrome");
        assert_eq!(s.traffic.top.browser[0].visitors, 1);
        assert_eq!(s.traffic.top.utm_source[0].key, "spring");
        assert_eq!(s.traffic.top.country[0].visitors, 1);

        let other = summary(pool, "app-1", "env-9", 24)
            .await
            .expect("env summary");
        assert_eq!((other.requests, other.s4xx, other.visitors), (0, 1, 1));
        assert!(
            summary(pool, "app-1", "", 25).await.is_err(),
            "window is locked to 24/168/720"
        );
    }

    /// First-day transition, duplicates and late arrivals (synthetic
    /// window against `traffic_summary`): pageviews and visitors on the
    /// boundary day count only from `since_hour`; a visitor first seen
    /// before it but again inside it counts; an out-of-order
    /// earlier-hour duplicate never moves `last_seen_hour` backwards;
    /// the next whole day counts in full from the maintained counter.
    #[tokio::test]
    async fn traffic_window_clips_boundary_day_by_last_seen_hour() {
        let db = crate::db::metrics::tests::FileDb::new().await;
        let pool = &db.pool;
        let mut conn = pool.acquire().await.expect("conn");
        let day = 20_000i64;
        let at = |d: i64, h: i64| hour_stamp(d * 86_400_000 + h * 3_600_000);
        let since = at(day, 10);
        // hash-c only before the window; hash-a before and inside it.
        record_pageview(
            &mut conn,
            "app-1",
            "",
            &at(day, 1),
            day,
            &dims(),
            Some("hash-c"),
        )
        .await
        .expect("early");
        record_pageview(
            &mut conn,
            "app-1",
            "",
            &at(day, 2),
            day,
            &dims(),
            Some("hash-a"),
        )
        .await
        .expect("early a");
        record_pageview(
            &mut conn,
            "app-1",
            "",
            &at(day, 12),
            day,
            &dims(),
            Some("hash-a"),
        )
        .await
        .expect("inside a");
        // hash-b inside the window first, then a late duplicate stamped
        // before it: last_seen_hour must stay at the later hour.
        record_pageview(
            &mut conn,
            "app-1",
            "",
            &at(day, 13),
            day,
            &dims(),
            Some("hash-b"),
        )
        .await
        .expect("inside b");
        record_pageview(
            &mut conn,
            "app-1",
            "",
            &at(day, 3),
            day,
            &dims(),
            Some("hash-b"),
        )
        .await
        .expect("late b");
        record_served(
            &mut conn,
            "app-1",
            "",
            &at(day, 13),
            day,
            200,
            "/x",
            Some("hash-b"),
        )
        .await
        .expect("served b");
        record_served(
            &mut conn,
            "app-1",
            "",
            &at(day, 3),
            day,
            200,
            "/x",
            Some("hash-b"),
        )
        .await
        .expect("late served b");

        let t = traffic_summary(&mut conn, "app-1", "", day, day, &since)
            .await
            .expect("slice");
        assert_eq!(
            t.pageviews, 2,
            "only the 12:00 and 13:00 pageviews are in-window"
        );
        assert_eq!(
            t.visitors, 2,
            "hash-a (again in-window) and hash-b count; hash-c does not"
        );
        // Whole-day counter keeps every distinct row even though the
        // window clips the boundary day: 3 pageview hashes x 7 cells
        // plus hash-b's request cell.
        let (total_n,): (i64,) = sqlx::query_as(
            "SELECT n FROM metrics.traffic_visitor_counter \
             WHERE app_id = 'app-1' AND environment_id = '' AND day = ? \
               AND scope = '__total__'",
        )
        .bind(day)
        .fetch_one(&mut *conn)
        .await
        .expect("counter");
        assert_eq!(total_n, 22);
        let (b_seen,): (String,) = sqlx::query_as(
            "SELECT last_seen_hour FROM metrics.traffic_visitor \
             WHERE app_id = 'app-1' AND environment_id = '' AND day = ? \
               AND scope = 'pageview' AND dim = 'total' AND visitor_hash = 'hash-b'",
        )
        .bind(day)
        .fetch_one(&mut *conn)
        .await
        .expect("hash-b pageview row");
        assert_eq!(
            b_seen,
            at(day, 13),
            "a late earlier-hour duplicate must not move last_seen_hour backwards"
        );
        let (b_req_seen,): (String,) = sqlx::query_as(
            "SELECT last_seen_hour FROM metrics.traffic_visitor \
             WHERE app_id = 'app-1' AND environment_id = '' AND day = ? \
               AND scope = 'request' AND visitor_hash = 'hash-b'",
        )
        .bind(day)
        .fetch_one(&mut *conn)
        .await
        .expect("hash-b request row");
        assert_eq!(b_req_seen, at(day, 13));

        // The next day is wholly inside the window: its pageview and
        // visitor count in full (hash-a counts again, daily-unique sum).
        record_pageview(
            &mut conn,
            "app-1",
            "",
            &at(day + 1, 0),
            day + 1,
            &dims(),
            Some("hash-a"),
        )
        .await
        .expect("next day");
        let t2 = traffic_summary(&mut conn, "app-1", "", day, day + 1, &since)
            .await
            .expect("slice 2");
        assert_eq!(t2.pageviews, 3);
        assert_eq!(t2.visitors, 3);
        drop(conn);
    }

    /// Through `summary` itself (24 h ending now): activity one hour
    /// before `since_hour` on the boundary day never leaks into either
    /// visitor count or pageviews, exactly like requests.
    #[tokio::test]
    async fn summary_first_day_starts_at_since_hour() {
        let db = crate::db::metrics::tests::FileDb::new().await;
        let pool = &db.pool;
        let now_ms = Utc::now().timestamp_millis();
        let since_hour_ms = (now_ms - 24 * 3_600_000).div_euclid(3_600_000) * 3_600_000;
        let early_ms = since_hour_ms - 3_600_000;
        let in_h = hour_stamp(since_hour_ms);
        let early_h = hour_stamp(early_ms);
        let now_h = hour_stamp(now_ms.div_euclid(3_600_000) * 3_600_000);
        let mut conn = pool.acquire().await.expect("conn");
        record_served(
            &mut conn,
            "app-1",
            "",
            &early_h,
            day_of_ms(early_ms),
            200,
            "/early",
            Some("hash-early"),
        )
        .await
        .expect("early served");
        record_served(
            &mut conn,
            "app-1",
            "",
            &in_h,
            day_of_ms(since_hour_ms),
            200,
            "/in",
            Some("hash-in"),
        )
        .await
        .expect("in served");
        record_served(
            &mut conn,
            "app-1",
            "",
            &now_h,
            day_of_ms(now_ms),
            200,
            "/now",
            Some("hash-today"),
        )
        .await
        .expect("today served");
        record_pageview(
            &mut conn,
            "app-1",
            "",
            &early_h,
            day_of_ms(early_ms),
            &dims(),
            Some("hash-early"),
        )
        .await
        .expect("early pageview");
        record_pageview(
            &mut conn,
            "app-1",
            "",
            &in_h,
            day_of_ms(since_hour_ms),
            &dims(),
            Some("hash-in"),
        )
        .await
        .expect("in pageview");
        drop(conn);

        let s = summary(pool, "app-1", "", 24).await.expect("summary");
        assert_eq!(
            s.visitors, 2,
            "hash-in (boundary hour) and hash-today count; hash-early is before since_hour"
        );
        assert_eq!(s.traffic.pageviews, 1);
        assert_eq!(s.traffic.visitors, 1);
    }

    /// The daily traffic-key cap still folds the 101st distinct page of
    /// a day into `(other)`, now decided against the hourly rows.
    #[tokio::test]
    async fn pageview_daily_key_cap_folds_overflow_to_other() {
        let db = crate::db::metrics::tests::FileDb::new().await;
        let pool = &db.pool;
        let mut conn = pool.acquire().await.expect("conn");
        let day = 20_001i64;
        let hour = hour_stamp(day * 86_400_000 + 5 * 3_600_000);
        for i in 0..=MAX_TRAFFIC_KEYS_PER_DIM {
            let mut d = dims();
            d.page = format!("/p{i}");
            record_pageview(&mut conn, "app-1", "", &hour, day, &d, None)
                .await
                .expect("pageview");
        }
        let (distinct, total): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(DISTINCT key), SUM(pageviews) FROM metrics.traffic_pageview_hour \
             WHERE app_id = 'app-1' AND environment_id = '' AND day = ? AND dim = 'page'",
        )
        .bind(day)
        .fetch_one(&mut *conn)
        .await
        .expect("page rows");
        assert_eq!(
            distinct,
            MAX_TRAFFIC_KEYS_PER_DIM + 1,
            "100 kept keys plus (other)"
        );
        assert_eq!(total, MAX_TRAFFIC_KEYS_PER_DIM + 1);
        let (other,): (i64,) = sqlx::query_as(
            "SELECT pageviews FROM metrics.traffic_pageview_hour \
             WHERE app_id = 'app-1' AND environment_id = '' AND day = ? \
               AND dim = 'page' AND key = '(other)'",
        )
        .bind(day)
        .fetch_one(&mut *conn)
        .await
        .expect("(other) row");
        assert_eq!(other, 1);
        drop(conn);
    }
}
