//! Request feed from the Caddy access log.
//!
//! Caddy appends one JSON line per request to the file next to the Caddyfile
//! (see caddy.rs `push_block`). Each reconcile tick consumes new lines,
//! attributes tenant hosts to apps, and folds them into the fleet's hourly
//! counters (`metrics/hourly.rs`) and its per-dimension breakdown
//! (`metrics.app_hour_dim`): the status class, latency and timestamp inside
//! the line's own transaction, so a line is counted exactly once or not at
//! all. Only lines a fleet's own `reverse_proxy` answered count
//! ([`served_by_fleet`]) — a redirect, a gate refusal, an edge 429 or an
//! error page the edge rendered itself is not a request.
//!
//! Exactly-once is the transaction plus the cursor: a line's counters, its
//! four dimension upserts and its trace backfill commit in one transaction,
//! and the offset advances (and is persisted) only after that commit — so a
//! mid-loop DB error re-reads exactly the lines that were not applied, never
//! one that already was, and a retried line is all-or-nothing.
//!
//! The same line carries the trace → request join the error ingest backfills
//! with: a classified (browser, os) pair, the query-less path, method and
//! status. Privacy: the persisted breakdown keeps only classified values — a
//! coarse browser/OS name (an empty OS reads as `Other`), the query-less
//! path, and the referrer's bare host (named social/search sources by name,
//! empty as `Direct`); referrer paths and queries are never stored, and each
//! (app, environment, hour, kind) keeps at most 50 distinct values before
//! overflow counts under `(other)`. The separate Void visit-analytics table
//! (`db::traffic_visit`, only while the project's analytics switch is on and
//! only for production) additionally stores the raw User-Agent truncated to
//! 512 bytes for the CLI's `--by ua` breakdown, under per-day cardinality
//! bounds documented in that module.
//! The one raw identity read here is Caddy's `client_ip` (resolved against
//! configured trusted proxies — never `remote_ip`, never a spoofable
//! header): it is HMACed in `db::traffic::visitor_hash` inside the line's
//! transaction and never persisted, logged or copied anywhere else.
//! Traffic rows ride the same transaction (`db::traffic::record_served`,
//! `db::traffic::record_pageview`), so the summary counts exactly the
//! fleet-served population.
//!
//! Offset tracking survives restarts via a sidecar file next to the log
//! (`access-log.offset`, holding `ino:off`). Caddy opens the log O_APPEND,
//! so truncating below can't strand its file offset; truncation still only
//! fires when the size is unchanged since the read, closing the usual race.
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use crate::config::Config;
use crate::db;
use crate::edge::edge::{normalize_edge_host, parse_edge_slug, parse_env_host};
use crate::telemetry::errors::{RequestCtx, RequestIndex};
use crate::telemetry::metrics::hourly;
/// Log lines are tiny; past this the file is truncated after consuming.
const TRUNCATE_BYTES: u64 = 2 * 1024 * 1024;
/// Burst guard: past this, scan the skipped bytes for their fleets and jump
/// to the end, rather than buffering it all.
const MAX_CATCHUP_BYTES: u64 = 8 * 1024 * 1024;
/// The burst scan streams the skipped region through this chunk: it never
/// holds more than one chunk plus one bounded line prefix, however large the
/// burst is.
const SCAN_CHUNK_BYTES: usize = 64 * 1024;
/// A line's host lives in its first bytes — Caddy's default JSON access log
/// writes the fixed envelope (`level`, `ts`, `logger`, `msg`) then
/// `request.remote_ip/remote_port/client_ip/proto/method/host`, so
/// `request.host` lands within a few hundred bytes and the header block (the
/// part header inflation bloats) only follows `uri`. An over-long line still
/// attributes from this prefix; the rest is skipped without buffering.
const SCAN_LINE_PREFIX_MAX: usize = 8 * 1024;
/// Caddy writes here (its view of the shared volume); the runner reads the
/// same file. Single source of truth is `CADDY_ACCESS_LOG`.
pub fn access_log_path(cfg: &Config) -> PathBuf {
    PathBuf::from(&cfg.caddy_access_log)
}

fn offset_path(cfg: &Config) -> PathBuf {
    std::path::Path::new(&cfg.caddy_access_log)
        .parent()
        .map(|p| p.join("access-log.offset"))
        .unwrap_or_else(|| PathBuf::from("access-log.offset"))
}

/// Coarse (browser, os) pair for a User-Agent. Order matters: mobile UAs
/// carry desktop browser tokens (Chrome UAs contain `Safari`, Edge contains
/// `Chrome`), and iPads in desktop mode are indistinguishable from Macs —
/// they count as macOS, a known blind spot of server-side detection.
/// Anything unrecognized keeps a non-empty browser (`Other`, `Bot`, `CLI`,
/// `Unknown`) with an empty os, so grouping never drops rows.
pub fn device_classify(ua: &str) -> (&'static str, &'static str) {
    let u = ua.to_lowercase();
    if u.trim().is_empty() {
        return ("Unknown", "");
    }
    if u.contains("bot")
        || u.contains("crawl")
        || u.contains("spider")
        || u.contains("slurp")
        || u.contains("mediapartners")
    {
        return ("Bot", "");
    }
    if u.contains("curl")
        || u.contains("wget")
        || u.contains("python")
        || u.contains("go-http")
        || u.contains("axios")
        || u.contains("httpie")
    {
        return ("CLI", "");
    }
    if u.contains("iphone") || u.contains("ipad") || u.contains("ipod") {
        let browser = if u.contains("crios") {
            "Chrome"
        } else if u.contains("fxios") {
            "Firefox"
        } else if u.contains("edgios") {
            "Edge"
        } else {
            "Safari"
        };
        return (browser, "iOS");
    }
    if u.contains("android") {
        let browser = if u.contains("edga") {
            "Edge"
        } else if u.contains("opr/") {
            "Opera"
        } else if u.contains("firefox") {
            "Firefox"
        } else if u.contains("samsungbrowser") {
            "Samsung"
        } else if u.contains("chrome") {
            "Chrome"
        } else {
            "Other"
        };
        return (browser, "Android");
    }
    let browser = if u.contains("edg/") {
        "Edge"
    } else if u.contains("opr/") || u.contains("opera mini") {
        "Opera"
    } else if u.contains("firefox") {
        "Firefox"
    } else if u.contains("chrome") || u.contains("crios") {
        "Chrome"
    } else if u.contains("safari") {
        "Safari"
    } else {
        return ("Other", "");
    };
    let os = if u.contains("windows") {
        "Windows"
    } else if u.contains("cros") {
        "ChromeOS"
    } else if u.contains("macintosh") || u.contains("mac os") {
        "macOS"
    } else if u.contains("linux") {
        "Linux"
    } else {
        return (browser, "");
    };
    (browser, os)
}

fn hour_bucket(ts_secs: i64) -> String {
    DateTime::<Utc>::from_timestamp(ts_secs, 0)
        .map(|d| d.format("%Y-%m-%dT%H:00:00Z").to_string())
        .unwrap_or_else(|| Utc::now().format("%Y-%m-%dT%H:00:00Z").to_string())
}

/// Request path with the query string stripped. Over-long paths (scan
/// noise) are rejected upstream by length.
fn split_path(uri: &str) -> &str {
    let path = uri.split('?').next().unwrap_or("/");
    if path.is_empty() {
        "/"
    } else {
        path
    }
}

/// Social networks and search engines served by name; everything else keeps
/// its bare host (paths and queries never stored — they can carry tokens).
/// Empty referrer (typed URL, bookmark, in-app navigation) is Direct.
pub(crate) fn ref_source(referrer: &str) -> String {
    let lower = referrer.trim().to_lowercase();
    if lower.is_empty() {
        return "Direct".to_string();
    }
    let host = lower
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(&lower);
    let host = host.split('/').next().unwrap_or(host);
    let host = host.split('@').next_back().unwrap_or(host);
    let host = host.split_once(':').map(|(h, _)| h).unwrap_or(host);
    const DOMAINS: &[(&str, &str)] = &[
        ("facebook.com", "Facebook"),
        ("fb.com", "Facebook"),
        ("fb.watch", "Facebook"),
        ("messenger.com", "Facebook"),
        ("instagram.com", "Instagram"),
        ("threads.com", "Threads"),
        ("threads.net", "Threads"),
        ("twitter.com", "X"),
        ("x.com", "X"),
        ("t.co", "X"),
        ("tiktok.com", "TikTok"),
        ("linkedin.com", "LinkedIn"),
        ("youtube.com", "YouTube"),
        ("youtu.be", "YouTube"),
        ("reddit.com", "Reddit"),
        ("pinterest.com", "Pinterest"),
        ("snapchat.com", "Snapchat"),
        ("whatsapp.com", "WhatsApp"),
        ("wa.me", "WhatsApp"),
        ("t.me", "Telegram"),
        ("discord.com", "Discord"),
        ("bsky.app", "Bluesky"),
        ("bing.com", "Bing"),
        ("duckduckgo.com", "DuckDuckGo"),
        ("baidu.com", "Baidu"),
        ("ecosia.org", "Ecosia"),
        ("search.brave.com", "Brave"),
    ];
    // Single-segment keys match any dot-separated segment — this is how
    // multi-TLD names (google.*, yahoo.*, yandex.*) work. Full-domain
    // matching above stays exact-or-dot-suffix, so `x.com` never matches
    // `x.company.com`.
    const SEGMENTS: &[(&str, &str)] = &[
        ("google", "Google"),
        ("yahoo", "Yahoo"),
        ("yandex", "Yandex"),
    ];
    for (key, label) in DOMAINS {
        if host == *key || host.ends_with(&format!(".{key}")) {
            return label.to_string();
        }
    }
    for seg in host.split('.') {
        if let Some((_, label)) = SEGMENTS.iter().find(|(k, _)| seg == *k) {
            return label.to_string();
        }
    }
    host.chars().take(64).collect()
}

/// One parsed tenant line.
struct Line {
    app_id: String,
    environment_id: String,
    bucket: String,
    /// Classified browser/OS for the breakdown (and the trace join below).
    /// An empty os reads as `Other` at write time, so grouping never drops
    /// rows.
    browser: &'static str,
    os: &'static str,
    /// Query-less path (length-capped in `parse_line`) for the breakdown
    /// and the trace join.
    path: String,
    /// Referrer source for the breakdown: a named source, the bare host, or
    /// `Direct` — never a path or query.
    source: String,
    /// The request's own start, in epoch microseconds (the log's `ts`): the
    /// hourly counters key their bucket on it and keep the newest one for the
    /// sleep sweeper.
    ts_us: i64,
    /// Edge latency in milliseconds, when the line carries `duration`.
    /// Caddy always does; a line without it still counts as a request, just
    /// without a latency sample.
    duration_ms: Option<i64>,
    /// The edge's status class: 5xx is the error count the counters carry.
    error: bool,
    /// Full upstream status, for the traffic tables' 4xx split, per-path
    /// 5xx and the pageview 2xx gate.
    status: i64,
    /// Caddy's verified `client_ip` for this request, transient: hashed
    /// by `db::traffic::visitor_hash` and discarded. `None` when the log
    /// carries none — the visitor is then skipped, never approximated.
    client_ip: Option<String>,
    /// Script-free pageview dimensions when the request classifies as
    /// one (`db::traffic::classify_pageview`); the 2xx gate is already
    /// applied there.
    pageview: Option<db::traffic::PageviewDims>,
    /// Void visit-analytics classification (`db::traffic_visit`): a
    /// successful document GET (including 304), excluding prefetches and
    /// monitors. Written to the separate visit table only while the project's
    /// analytics switch is on and only for production.
    visit: Option<db::traffic_visit::VisitView>,
    /// Whether the fleet's own `reverse_proxy` answered. Only these lines
    /// enter the hourly counters and the breakdown — see [`served_by_fleet`].
    served: bool,
    /// The `traceID` fleet sites log (`TENANT_TRACE` in the static edge
    /// config, `traceparent` on tenant/custom/env requests) with the request
    /// it names, for the error ingest (host/errors.rs). Non-fleet log lines
    /// carry no `traceID` (the log appender emits an empty value, which the
    /// parser filters).
    trace: Option<(String, RequestCtx)>,
}

/// Whether forwarded `Cf-*` headers on this access-log line may be believed:
/// the loopback forwarding path, or a peer inside the configured Cloudflare
/// trusted-proxy ranges. A public peer may send arbitrary CF-* headers.
pub(crate) fn remote_ip_trusted(cfg: &Config, v: &serde_json::Value) -> bool {
    v.pointer("/request/remote_ip")
        .and_then(serde_json::Value::as_str)
        .and_then(|raw| raw.parse::<std::net::IpAddr>().ok())
        .is_some_and(|peer| {
            ((cfg.tunnel_ingress || cfg.external_ingress) && peer.is_loopback())
                || (cfg.edge.trusted_proxies.cloudflare && cfg.edge.trusted_proxies.trusts(peer))
        })
}

/// Whether the line's response came from the fleet's own `reverse_proxy`.
///
/// The static edge config appends three fields to every serving-site line
/// (see `crate::edge::caddy`): `noite_upstream` is the upstream the last
/// `reverse_proxy` chose, `noite_edge_upstream` is the fleet upstream the
/// route table picked, and `noite_edge_error` marks a `handle_errors` page.
/// A fleet answered only when a proxy ran, on exactly the route's upstream,
/// that upstream is not the runner's own API (the `fallback`/`env-parked`
/// route proxies to the runner there, and the table publishes the same
/// address as the route's upstream), and the edge did not render its own
/// error page. The tenant's own 4xx/5xx still counts: its fleet produced the
/// response. A redirect, a gate refusal (the hop's API upstream), an edge 429
/// (no proxy ran), a fallback answer and the starting page do not — otherwise
/// one unauthenticated request per sleep window could keep any idle app awake
/// and inflate its counters.
pub(crate) fn served_by_fleet(v: &serde_json::Value, cfg: &Config) -> bool {
    let field = |name: &str| {
        v.pointer(&format!("/{name}"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
    };
    let upstream = field("noite_upstream");
    !upstream.is_empty()
        && upstream == field("noite_edge_upstream")
        && field("noite_edge_error").is_empty()
        && upstream != cfg.caddy_api_upstream
}

fn parse_line(
    line: &str,
    cfg: &Config,
    slug_id: &HashMap<String, String>,
    slug_env: &HashMap<String, String>,
    domain_id: &HashMap<String, String>,
    flat_hosts: &HashMap<String, (String, String)>,
) -> Option<Line> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let host = v
        .pointer("/request/host")
        .and_then(|x| x.as_str())
        .unwrap_or("");
    // A tenant host resolves to the app's production fleet; an environment
    // host (`<label>.<slug>.<base>`) to that environment's fleet, whose
    // rows key on the environment id; a canonical flat preview host
    // (`<slug-prefix>-p-<hash8>.<base>`) to the environment it names. Slugs
    // never contain dots, so the tenant and legacy parsers never claim the
    // same host (edge.rs pins this); a flat host is a single label, so it
    // parses as a slug shape and is resolved only by exact index lookup.
    let (app_id, environment_id) =
        attribute_host(host, cfg, slug_id, slug_env, domain_id, flat_hosts)?;
    let ua = first_header(&v, "User-Agent");
    let uri = v
        .pointer("/request/uri")
        .and_then(|x| x.as_str())
        .unwrap_or("/");
    let path = split_path(uri);
    if path.len() > 256 {
        return None;
    }
    let source = ref_source(first_header(&v, "Referer"));
    let ts = v.pointer("/ts").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let ts_us = (ts * 1_000_000.0) as i64;
    let status = v
        .pointer("/status")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    // Caddy logs `duration` in seconds (float). Keep it in whole milliseconds:
    // the histogram behind the percentiles is millisecond-scale.
    let duration_ms = v
        .pointer("/duration")
        .and_then(serde_json::Value::as_f64)
        .map(|secs| (secs * 1_000.0).round().max(0.0) as i64);
    let (browser, os) = device_classify(ua);
    let served = served_by_fleet(&v, cfg);
    // Traffic identity and pageview inputs, all transient: the verified
    // `client_ip` only (Caddy resolves it against configured trusted
    // proxies; `remote_ip` behind the local proxy hop and spoofable
    // forwarding headers never count as identity), plus the navigation
    // headers the classifier reads. Nothing raw is persisted — the
    // classifier keeps only bounded, classified keys.
    let method = v
        .pointer("/request/method")
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let client_ip = v
        .pointer("/request/client_ip")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let header_opt = |name: &str| {
        let value = first_header(&v, name);
        if value.is_empty() {
            None
        } else {
            Some(value)
        }
    };
    // A public peer may send arbitrary CF-* headers. Only attribute the
    // country on the loopback forwarding path or from a trusted CF proxy.
    let country = remote_ip_trusted(cfg, &v)
        .then(|| header_opt("Cf-Ipcountry"))
        .flatten();
    let pageview = db::traffic::classify_pageview(
        method,
        uri,
        host,
        status,
        header_opt("Sec-Fetch-Dest"),
        header_opt("Accept"),
        header_opt("Referer"),
        if ua.is_empty() { None } else { Some(ua) },
        country,
    );
    let content_type = response_header(&v, "Content-Type");
    let visit = db::traffic_visit::classify_visit(&db::traffic_visit::VisitRequest {
        method,
        path,
        host,
        status,
        sec_fetch_dest: header_opt("Sec-Fetch-Dest"),
        sec_fetch_mode: header_opt("Sec-Fetch-Mode"),
        purpose: header_opt("Purpose"),
        sec_purpose: header_opt("Sec-Purpose"),
        x_moz: header_opt("X-Moz"),
        x_purpose: header_opt("X-Purpose"),
        accept: header_opt("Accept"),
        referer: header_opt("Referer"),
        user_agent: if ua.is_empty() { None } else { Some(ua) },
        content_type: if content_type.is_empty() {
            None
        } else {
            Some(content_type)
        },
        country,
        sec_ch_ua_mobile: header_opt("Sec-Ch-Ua-Mobile"),
        sec_ch_ua: header_opt("Sec-Ch-Ua"),
    });
    let trace = v
        .pointer("/traceID")
        .and_then(|x| x.as_str())
        .filter(|t| !t.is_empty())
        .map(|t| {
            let method: String = method.chars().take(16).collect();
            (
                t.to_string(),
                RequestCtx {
                    method,
                    path: path.to_string(),
                    status,
                    browser,
                    os,
                },
            )
        });
    Some(Line {
        app_id,
        environment_id,
        bucket: hour_bucket(ts as i64),
        browser,
        os,
        path: path.to_string(),
        source,
        ts_us,
        duration_ms,
        error: status >= 500,
        status,
        client_ip,
        pageview,
        visit,
        trace,
        served,
    })
}

/// First value of a Caddy JSON header (arrays) or the plain string.
fn header_value(h: &serde_json::Value) -> &str {
    if let Some(arr) = h.as_array() {
        arr.first().and_then(|x| x.as_str()).unwrap_or("")
    } else {
        h.as_str().unwrap_or("")
    }
}

fn first_header<'a>(v: &'a serde_json::Value, name: &str) -> &'a str {
    v.pointer(&format!("/request/headers/{name}"))
        .map(header_value)
        .unwrap_or("")
}

/// A response header from Caddy's `resp_headers` object, matched
/// case-insensitively (Caddy canonicalizes header keys).
fn response_header<'a>(v: &'a serde_json::Value, name: &str) -> &'a str {
    let Some(map) = v
        .pointer("/resp_headers")
        .and_then(serde_json::Value::as_object)
    else {
        return "";
    };
    map.iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| header_value(value))
        .unwrap_or("")
}

/// A host's fleet: the production fleet for a tenant host, the environment's
/// fleet for a legacy environment host, the owning app for a verified custom
/// domain, and the indexed environment for a canonical flat preview host.
/// This is the edge table's ownership: tenant and verified custom hosts win
/// every collision, so a preview's flat host never captures traffic the
/// publisher routed to a tenant or a custom domain. The legacy two-level
/// host keeps the resolution it always had. The burst scan and the consuming
/// tail share this function, so both touch exactly the same fleets.
fn attribute_host(
    raw_host: &str,
    cfg: &Config,
    slug_id: &HashMap<String, String>,
    slug_env: &HashMap<String, String>,
    domain_id: &HashMap<String, String>,
    flat_hosts: &HashMap<String, (String, String)>,
) -> Option<(String, String)> {
    // One normalization for every route: the Go edge strips one host:port
    // colon and one trailing dot before it matches, so the same normalized
    // hostname must drive tenant, legacy environment, verified custom and
    // flat resolution. Resolving each shape from the raw request host would
    // let a dotted tenant or custom host miss its higher-precedence route and
    // hand the traffic to a preview's flat host. A malformed authority
    // (leading dot, repeated terminal dots, extra colon, whitespace) names no
    // served route and is dropped.
    let host = normalize_edge_host(raw_host)?;
    let host = host.as_str();
    let bases = cfg.tenant_bases();
    // A tenant host resolves to production, and keeps the host on the edge
    // when a preview's flat label happens to spell it.
    if let Some(slug) = parse_edge_slug(host, &bases) {
        if let Some(id) = slug_id.get(&slug) {
            return Some((id.clone(), String::new()));
        }
    }
    // The legacy two-level environment host, unchanged: a host of that shape
    // resolves only through the fleet maps (or nowhere), never as a custom
    // domain or a flat host.
    if let Some((slug, label)) = parse_env_host(host, &bases) {
        let key = format!("{slug}.{label}");
        return match (slug_id.get(&key), slug_env.get(&key)) {
            (Some(id), Some(env)) => Some((id.clone(), env.clone())),
            _ => None,
        };
    }
    // A verified custom domain is the app's own traffic, served by the same
    // edge: without this the counters (and the idle clock that reads them)
    // would see nothing for an app on its own hostname. A custom claim on a
    // preview's flat host keeps the traffic, as the edge table gives custom
    // routes priority over environment routes.
    if let Some(id) = domain_id.get(host) {
        return Some((id.clone(), String::new()));
    }
    // The canonical flat preview host: attributed only when the exact
    // hostname is in the index built from real environment rows. An unknown
    // hash, another base, or another project's host is no fleet's traffic.
    flat_hosts.get(host).cloned()
}

/// The line's request host, found with a byte search for Caddy's JSON
/// `request.host` field — no JSON parse of the dropped burst. The first
/// occurrence wins: the fixed envelope before it carries no `host` key, and
/// attacker-controlled header values only follow it. Returns `None` for a
/// missing, empty, unterminated or badly escaped value; never panics.
fn scan_line_host(line: &[u8]) -> Option<String> {
    const NEEDLE: &[u8] = b"\"host\":\"";
    let mut pos = line.windows(NEEDLE.len()).position(|w| w == NEEDLE)? + NEEDLE.len();
    let mut out = Vec::new();
    while let Some(&b) = line.get(pos) {
        match b {
            b'"' => {
                return if out.is_empty() {
                    None
                } else {
                    String::from_utf8(out).ok()
                };
            }
            b'\\' => {
                pos += 1;
                out.push(*line.get(pos)?);
                pos += 1;
            }
            0x00..=0x1f => return None,
            _ => {
                out.push(b);
                pos += 1;
            }
        }
    }
    None
}

/// Stream-scan at most `limit` bytes for request hosts, holding never more
/// than one chunk plus one bounded line prefix: whole lines attribute from
/// their bytes, over-long lines from their prefix (the host precedes the
/// header block), and a trailing partial line stays unread — the consume
/// loop picks it up once its newline lands. Returns each distinct attributed
/// fleet once.
fn scan_skipped_hosts(
    reader: &mut impl std::io::Read,
    mut limit: u64,
    cfg: &Config,
    slug_id: &HashMap<String, String>,
    slug_env: &HashMap<String, String>,
    domain_id: &HashMap<String, String>,
    flat_hosts: &HashMap<String, (String, String)>,
) -> anyhow::Result<HashSet<(String, String)>> {
    let mut found = HashSet::new();
    let mut chunk = vec![0u8; SCAN_CHUNK_BYTES];
    let mut prefix: Vec<u8> = Vec::new();
    let mut over_long = false;
    while limit > 0 {
        let want = (chunk.len() as u64).min(limit) as usize;
        let n = reader.read(&mut chunk[..want])?;
        if n == 0 {
            break;
        }
        limit -= n as u64;
        let mut start = 0;
        for (i, b) in chunk[..n].iter().enumerate() {
            if *b != b'\n' {
                continue;
            }
            if !over_long {
                prefix.extend_from_slice(&chunk[start..i]);
            }
            // Whole lines attribute from their bytes, over-long lines from
            // the capped prefix they left behind.
            if let Some(host) = scan_line_host(&prefix) {
                if let Some(target) =
                    attribute_host(&host, cfg, slug_id, slug_env, domain_id, flat_hosts)
                {
                    found.insert(target);
                }
            }
            prefix.clear();
            over_long = false;
            start = i + 1;
        }
        if start < n && !over_long {
            if prefix.len() + (n - start) > SCAN_LINE_PREFIX_MAX {
                let take = SCAN_LINE_PREFIX_MAX.saturating_sub(prefix.len());
                prefix.extend_from_slice(&chunk[start..start + take]);
                over_long = true;
            } else {
                prefix.extend_from_slice(&chunk[start..n]);
            }
        }
    }
    Ok(found)
}

/// Open the log at `pos` and stream-scan the next `len` bytes for request
/// hosts (see `scan_skipped_hosts`). A replaced file mid-scan just ends the
/// scan early; the cursor still jumps past the burst.
#[allow(clippy::too_many_arguments)]
fn scan_skipped_region(
    path: &std::path::Path,
    pos: u64,
    len: u64,
    cfg: &Config,
    slug_id: &HashMap<String, String>,
    slug_env: &HashMap<String, String>,
    domain_id: &HashMap<String, String>,
    flat_hosts: &HashMap<String, (String, String)>,
) -> anyhow::Result<HashSet<(String, String)>> {
    use std::io::Seek;
    let mut file = std::fs::File::open(path)?;
    file.seek(std::io::SeekFrom::Start(pos))?;
    scan_skipped_hosts(
        &mut file, len, cfg, slug_id, slug_env, domain_id, flat_hosts,
    )
}

/// The access-log tail cursor, persisted as the `ino:off` sidecar. The pair
/// is the whole state: an inode change or a shrink resets to `Fresh`, and a
/// corrupt sidecar reads as `Fresh`.
///
/// stateDiagram-v2
///   [*] --> Fresh
///   Fresh --> At: first consumed line
///   At --> At: line consumed
///   At --> Fresh: inode changed / file shrank / burst skipped
///   Fresh --> At: next consumed line
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OffsetState {
    Fresh,
    At { ino: u64, off: u64 },
}

impl OffsetState {
    fn read(path: &std::path::Path) -> Self {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let (ino, off) = text.trim().split_once(':').unwrap_or(("", ""));
        match (ino.parse(), off.parse()) {
            (Ok(ino), Ok(off)) => Self::At { ino, off },
            _ => Self::Fresh,
        }
    }

    /// Apply the file's identity and length: a replaced or shrunk file starts
    /// over.
    fn resolved(self, ino: u64, len: u64) -> Self {
        match self {
            Self::At { ino: saved, off } if saved == ino && off <= len => Self::At { ino, off },
            _ => Self::At { ino, off: 0 },
        }
    }

    fn pos(self) -> u64 {
        match self {
            Self::Fresh => 0,
            Self::At { off, .. } => off,
        }
    }

    /// Advance past one consumed line (its bytes plus the newline).
    fn advance(self, ino: u64, bytes: u64) -> Self {
        Self::At {
            ino,
            off: self.pos() + bytes,
        }
    }

    /// Skip to the end (burst guard): the bytes are dropped, not counted.
    fn skipped_to(ino: u64, len: u64) -> Self {
        Self::At { ino, off: len }
    }

    fn persist(self, path: &std::path::Path) -> std::io::Result<()> {
        match self {
            Self::Fresh => std::fs::write(path, "0:0"),
            Self::At { ino, off } => std::fs::write(path, format!("{ino}:{off}")),
        }
    }
}

/// Walk whole lines from `cursor`, applying each and persisting the cursor
/// immediately after its rows commit. Stops at the first failure or at a
/// trailing partial line, so no persisted cursor ever claims a line whose
/// writes did not land.
struct Tail<'a> {
    pool: &'a SqlitePool,
    cfg: &'a Config,
    slug_id: &'a HashMap<String, String>,
    slug_env: &'a HashMap<String, String>,
    /// Verified custom `hostname → app_id`: the edge serves those hosts too, so
    /// their requests belong to the owning app.
    domain_id: &'a HashMap<String, String>,
    /// Canonical flat preview `hostname → (app_id, environment_id)`: the
    /// exact flat labels the edge routes to an environment's own fleet.
    flat_hosts: &'a HashMap<String, (String, String)>,
    requests: &'a mut RequestIndex,
}

/// Commit one access-log line: the trace backfill, the fleet's hourly
/// counters and its four breakdown values in one transaction. A failed
/// statement or commit applies nothing, so the retried line is not counted
/// twice.
async fn apply_line(tail: &mut Tail<'_>, l: &Line) -> anyhow::Result<()> {
    let mut tx = tail.pool.begin().await?;
    if let Some((trace_id, ctx)) = &l.trace {
        db::backfill_trace_request(
            &mut tx,
            &l.app_id,
            &l.environment_id,
            &db::AccessTrace {
                trace_id,
                method: &ctx.method,
                path: &ctx.path,
                http_status: ctx.status,
                browser: ctx.browser,
                os: ctx.os,
                backfill: tail.requests.is_pending(trace_id),
            },
        )
        .await?;
    }
    // The hourly counters, the breakdown and the idle clock they feed are
    // fleet activity: an edge-answered line (redirect, gate refusal, 429,
    // starting page) neither served the app nor proves anyone used it.
    if l.served {
        hourly::record_request(
            &mut tx,
            hourly::Key {
                app_id: &l.app_id,
                environment_id: &l.environment_id,
                bucket_hour: &l.bucket,
            },
            l.ts_us,
            l.duration_ms,
            l.error,
        )
        .await?;
        if l.error {
            db::record_fleet_failure(&mut tx, &l.app_id, &l.environment_id, l.ts_us).await?;
        }
        // An empty OS is a real slice of traffic (`Other`, `Bot`, `CLI`);
        // the classifier reports it empty, and the breakdown names it.
        let os = if l.os.is_empty() { "Other" } else { l.os };
        db::record_hour_dims(
            &mut tx,
            &l.app_id,
            &l.environment_id,
            &l.bucket,
            &[
                (db::DimKind::Browser, l.browser),
                (db::DimKind::Os, os),
                (db::DimKind::Path, l.path.as_str()),
                (db::DimKind::Referrer, l.source.as_str()),
            ],
        )
        .await?;
        // Traffic summary rows ride the same transaction: the 4xx split,
        // the normalized top-path row, the all-request visitor hash and,
        // for a classified pageview, its per-dimension counts. The raw
        // client IP is hashed here and nowhere else; no verified
        // identity (or loopback/malformed) simply records no visitor.
        let day = db::traffic::day_of_us(l.ts_us);
        let visitor = db::traffic::visitor_hash(
            tail.cfg,
            &l.app_id,
            &l.environment_id,
            day,
            l.client_ip.as_deref(),
        );
        db::traffic::record_served(
            &mut tx,
            &l.app_id,
            &l.environment_id,
            &l.bucket,
            day,
            l.status,
            &db::traffic::normalize_path(&l.path),
            visitor.as_deref(),
        )
        .await?;
        if let Some(dims) = &l.pageview {
            db::traffic::record_pageview(
                &mut tx,
                &l.app_id,
                &l.environment_id,
                &l.bucket,
                day,
                dims,
                visitor.as_deref(),
            )
            .await?;
        }
        // Void visit analytics: production only (Void excludes previews) and
        // only while the project's analytics switch is on.
        if let Some(visit) = &l.visit {
            if l.environment_id.is_empty()
                && db::traffic_visit::analytics_enabled(&mut tx, &l.app_id).await?
            {
                db::traffic_visit::record_visit(
                    &mut tx,
                    &l.app_id,
                    &l.environment_id,
                    &l.bucket,
                    day,
                    visit,
                )
                .await?;
            }
        }
    }
    tx.commit().await?;
    Ok(())
}

async fn consume_lines(
    tail: &mut Tail<'_>,
    bytes: &[u8],
    ino: u64,
    mut cursor: OffsetState,
    offset_file: &std::path::Path,
) -> anyhow::Result<OffsetState> {
    let mut pos = cursor.pos() as usize;
    while pos < bytes.len() {
        let rest = &bytes[pos..];
        // Only whole lines move the cursor: an in-flight append is read next
        // tick, not counted without its newline.
        let Some(nl) = rest.iter().position(|b| *b == b'\n') else {
            break;
        };
        let line = &rest[..nl];
        let advance_by = nl as u64 + 1;
        if let Ok(text) = std::str::from_utf8(line) {
            if !text.is_empty() {
                if let Some(l) = parse_line(
                    text,
                    tail.cfg,
                    tail.slug_id,
                    tail.slug_env,
                    tail.domain_id,
                    tail.flat_hosts,
                ) {
                    apply_line(tail, &l).await?;
                    if let Some((trace_id, ctx)) = l.trace {
                        tail.requests.clear_pending(&trace_id);
                        tail.requests.insert(trace_id, ctx);
                    }
                }
            }
        }
        cursor = cursor.advance(ino, advance_by);
        cursor.persist(offset_file)?;
        pos += advance_by as usize;
    }
    Ok(cursor)
}

/// Consume new access-log lines into the fleet's hourly counters and its
/// per-dimension breakdown. A missing log (Caddy not yet reloaded) is a
/// silent skip. Environment hosts attribute to the environment's own (app,
/// environment) rows; the trace → request index is shared (trace ids are
/// unique per request).
///
/// The offset advances (and is persisted) only after a line's rows commit, so
/// a mid-loop DB error re-reads exactly the lines that were not applied — never
/// one that already was. A trailing partial line stays unread until its
/// newline lands.
pub async fn tick(
    pool: &SqlitePool,
    cfg: &Config,
    slug_id: &HashMap<String, String>,
    slug_env: &HashMap<String, String>,
    domain_id: &HashMap<String, String>,
    flat_hosts: &HashMap<String, (String, String)>,
    requests: &mut RequestIndex,
) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let path = access_log_path(cfg);
    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(_) => return Ok(()),
    };
    let offset_file = offset_path(cfg);
    let mut cursor = OffsetState::read(&offset_file).resolved(meta.ino(), meta.len());
    let len = meta.len();
    if cursor.pos() == len {
        return Ok(());
    }
    if len - cursor.pos() > MAX_CATCHUP_BYTES {
        let skipped = len - cursor.pos();
        tracing::warn!(skipped, "access log burst skipped");
        // The skipped bytes are dropped, not counted — but they still name
        // their fleets. Stream-scan the region for request hosts and touch
        // each distinct fleet's idle clock at the skip time, so every fleet's
        // clock stays trustworthy through the burst. The scan holds one chunk
        // plus one bounded line prefix, never the burst; a scan or touch
        // failure aborts before the cursor moves, so the next tick retries
        // the whole skip instead of leaving a silent blind spot.
        let skip_us = Utc::now().timestamp_micros();
        let targets = scan_skipped_region(
            &path,
            cursor.pos(),
            skipped,
            cfg,
            slug_id,
            slug_env,
            domain_id,
            flat_hosts,
        )?;
        if !targets.is_empty() {
            let mut tx = pool.begin().await?;
            let bucket = hour_bucket(skip_us / 1_000_000);
            for (app_id, environment_id) in &targets {
                hourly::touch_request(
                    &mut tx,
                    hourly::Key {
                        app_id,
                        environment_id,
                        bucket_hour: &bucket,
                    },
                    skip_us,
                )
                .await?;
            }
            tx.commit().await?;
        }
        cursor = OffsetState::skipped_to(meta.ino(), len);
        cursor.persist(&offset_file)?;
    }
    if cursor.pos() < len {
        let bytes = std::fs::read(&path)?;
        let mut tail = Tail {
            pool,
            cfg,
            slug_id,
            slug_env,
            domain_id,
            flat_hosts,
            requests,
        };
        consume_lines(&mut tail, &bytes, meta.ino(), cursor, &offset_file).await?;
    }
    // Bound growth: truncate only when nothing was appended mid-tick and the
    // file is still the one we read (a rotation in the window is left alone).
    let unchanged = std::fs::metadata(&path)
        .map(|m| m.ino() == meta.ino() && m.len() == len)
        .unwrap_or(false);
    if len > TRUNCATE_BYTES && unchanged {
        // File::create truncates in place: the inode survives, so the saved
        // offset resets to zero under the same inode.
        std::fs::File::create(&path)?;
        OffsetState::At {
            ino: meta.ino(),
            off: 0,
        }
        .persist(&offset_file)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P1: a mid-loop DB error must not re-consume the lines that already
    /// committed. The old tail wrote the offset only after the whole loop, so
    /// the retry double counted device/path/referrer stats.
    #[tokio::test]
    async fn a_mid_loop_db_error_never_double_counts_earlier_lines() {
        let dir = std::env::temp_dir().join(format!("noite-accesslog-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        // First line: commits. Second: its hourly write is what the trigger
        // below rejects, before that line's transaction commits.
        // Both are fleet-served (the log fields the counters gate on), so the
        // hourly row is what this test checks.
        let first = "{\"request\":{\"host\":\"blog.localhost\",\"uri\":\"/ok\",\"method\":\"GET\",\"headers\":{\"User-Agent\":[\"Mozilla/5.0 (X11; Linux x86_64) Chrome/131.0.0.0 Safari/537.36\"]}},\"status\":200,\"noite_upstream\":\"127.0.0.1:9000\",\"noite_edge_upstream\":\"127.0.0.1:9000\"}\n";
        let second = "{\"request\":{\"host\":\"blog.localhost\",\"uri\":\"/bot\",\"method\":\"GET\",\"headers\":{\"User-Agent\":[\"Googlebot/2.1\"]}},\"status\":200,\"noite_upstream\":\"127.0.0.1:9000\",\"noite_edge_upstream\":\"127.0.0.1:9000\"}\n";
        let log = dir.join("access.log");
        std::fs::write(&log, format!("{first}{second}")).expect("write log");
        let mut cfg = crate::config::config_for_tests();
        cfg.caddy_access_log = log.display().to_string();
        let pool = crate::db::connect(&format!(
            "sqlite:{}?mode=rwc",
            dir.join("noite.sqlite").display()
        ))
        .await
        .expect("file db");
        let mut slug_id = HashMap::new();
        slug_id.insert("blog".to_string(), "app-id".to_string());
        let mut requests = RequestIndex::default();
        sqlx::query(
            "CREATE TRIGGER metrics.boom BEFORE INSERT ON app_hour \
             WHEN NEW.requests = 2 BEGIN SELECT RAISE(ABORT, 'injected'); END",
        )
        .execute(&pool)
        .await
        .expect("trigger");
        let result = super::tick(
            &pool,
            &cfg,
            &slug_id,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &mut requests,
        )
        .await;
        assert!(result.is_err(), "the second line fails");
        let offset = std::fs::read_to_string(dir.join("access-log.offset")).expect("offset");
        assert_eq!(
            offset.split(':').nth(1).and_then(|o| o.parse::<u64>().ok()),
            Some(first.len() as u64),
            "the first line is persisted as consumed"
        );
        sqlx::query("DROP TRIGGER metrics.boom")
            .execute(&pool)
            .await
            .expect("drop trigger");
        super::tick(
            &pool,
            &cfg,
            &slug_id,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &mut requests,
        )
        .await
        .expect("retry succeeds");
        // Both lines count exactly once in the fleet's hourly counters: 2
        // requests, never 3. That row is the surviving product surface — it is
        // written in the same transaction as the line's analytics.
        let rows = crate::db::list_app_metrics(&pool, "app-id", "", "1970-01-01T00:00:00Z")
            .await
            .expect("read");
        assert_eq!(rows.len(), 1, "the fixtures' stamps share one hour");
        assert_eq!(rows[0].requests, 2, "no line is counted twice");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The line's own log fields decide whether the fleet answered. The
    /// static edge config logs the proxy's upstream, the route's fleet
    /// upstream and a marker on `handle_errors` pages.
    fn served_line(
        host: &str,
        status: u16,
        ts: f64,
        upstream: Option<&str>,
        edge_upstream: Option<&str>,
        edge_error: bool,
    ) -> String {
        let mut v = serde_json::json!({
            "request": {
                "host": host,
                "uri": "/x?y=1",
                "method": "GET",
                "headers": {"User-Agent": ["curl/8.18.0"], "Referer": [""]},
            },
            "status": status,
            "ts": ts,
            "duration": 0.012,
        });
        if let Some(upstream) = upstream {
            v["noite_upstream"] = upstream.into();
        }
        if let Some(edge) = edge_upstream {
            v["noite_edge_upstream"] = edge.into();
        }
        if edge_error {
            v["noite_edge_error"] = "1".into();
        }
        format!("{v}\n")
    }

    /// Fix: only a line the fleet's own `reverse_proxy` answered moves the
    /// hourly counters. The edge's own answers — the `:80` redirect, a
    /// `forward_auth` gate refusal, a rate-limit 429, the runner's
    /// `fallback`/`env-parked` endpoint, the starting page — used to count
    /// too, so one unauthenticated request per sleep window kept any app awake
    /// and inflated its metrics. The tenant's own 4xx still counts.
    #[tokio::test]
    async fn edge_answered_lines_never_move_the_counters() {
        let dir = std::env::temp_dir().join(format!(
            "noite-accesslog-served-{}",
            crate::models::new_id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let log = dir.join("access.log");
        let fleet = "127.0.0.1:9001";
        let api = "127.0.0.1:9000";
        let mut cfg = crate::config::config_for_tests();
        cfg.caddy_api_upstream = api.into();
        let ts = 1_767_225_600.0;
        let lines = [
            // The :80 site answers a 308 itself; no proxy ran.
            served_line("blog.localhost", 308, ts, None, None, false),
            // forward_auth refused: the hop's own upstream is the runner API.
            served_line("blog.localhost", 401, ts, Some(api), Some(fleet), false),
            // An edge rate-limit answer: the route's upstream is known, the
            // proxy never ran.
            served_line("blog.localhost", 429, ts, None, Some(fleet), false),
            // A fleet that is down still leaves its upstream in the
            // placeholder; `handle_errors` marks the page it rendered.
            served_line("blog.localhost", 503, ts, Some(fleet), Some(fleet), true),
            served_line(
                "blog.localhost",
                503,
                ts + 1.0,
                Some(fleet),
                Some(fleet),
                false,
            ),
            // The `fallback`/`env-parked` route proxies to the runner's own
            // endpoint, and the table publishes the same address as the
            // route's upstream: both fields agree, yet no fleet answered.
            served_line("blog.localhost", 200, ts + 5.0, Some(api), Some(api), false),
            // Served: 200 and the tenant's own 401 both count.
            served_line(
                "blog.localhost",
                200,
                ts + 10.0,
                Some(fleet),
                Some(fleet),
                false,
            ),
            served_line(
                "blog.localhost",
                401,
                ts + 20.0,
                Some(fleet),
                Some(fleet),
                false,
            ),
        ];
        std::fs::write(&log, lines.concat()).expect("write log");
        cfg.caddy_access_log = log.display().to_string();
        let pool = crate::db::connect(&format!(
            "sqlite:{}?mode=rwc",
            dir.join("noite.sqlite").display()
        ))
        .await
        .expect("file db");
        let slug_id = HashMap::from([("blog".to_string(), "app-id".to_string())]);
        let mut requests = RequestIndex::default();
        super::tick(
            &pool,
            &cfg,
            &slug_id,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &mut requests,
        )
        .await
        .expect("tick consumes the log");
        let mut conn = pool.acquire().await.expect("connection");
        let row = crate::db::get_app_hour(&mut conn, "app-id", "", &super::hour_bucket(ts as i64))
            .await
            .expect("read hour")
            .expect("the served lines created the hour");
        assert_eq!(row.requests, 3, "only the fleet-served lines count");
        assert_eq!(
            row.errors, 1,
            "the edge's starting page is not an app error"
        );
        assert_eq!(
            row.last_request_us,
            (ts + 20.0) as i64 * 1_000_000,
            "the idle clock only sees a fleet-served request"
        );
        drop(conn);
        assert_eq!(
            crate::db::fleet_failures_last_hour(&pool, "app-id", "", ts as i64 * 1_000_000)
                .await
                .unwrap(),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A burst skip drops every buffered line but still names its fleets: the
    /// scan touches each distinct fleet's idle clock at the skip time, while
    /// the burst stays uncounted — no counters, no dims.
    #[tokio::test]
    async fn a_burst_skip_touches_but_never_counts() {
        let dir =
            std::env::temp_dir().join(format!("noite-accesslog-skip-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let log = dir.join("access.log");
        // Header-inflated lines: the host sits early, kilobytes of junk
        // follow it.
        let junk = "x".repeat(4096);
        let line = |host: &str| {
            format!(
                "{{\"request\":{{\"host\":\"{host}\",\"uri\":\"/\",\"method\":\"GET\",\"headers\":{{\"X-Junk\":[\"{junk}\"]}}}},\"status\":200,\"ts\":1.0}}\n"
            )
        };
        let mut burst = String::new();
        while burst.len() <= MAX_CATCHUP_BYTES as usize + 1024 {
            burst.push_str(&line("blog.localhost"));
            burst.push_str(&line("shop.localhost"));
        }
        std::fs::write(&log, &burst).expect("write an oversized log");
        let mut cfg = crate::config::config_for_tests();
        cfg.caddy_access_log = log.display().to_string();
        let pool = crate::db::connect(&format!(
            "sqlite:{}?mode=rwc",
            dir.join("noite.sqlite").display()
        ))
        .await
        .expect("file db");
        let slug_id = HashMap::from([
            ("blog".to_string(), "app-blog".to_string()),
            ("shop".to_string(), "app-shop".to_string()),
        ]);
        let before = Utc::now();
        let mut requests = RequestIndex::default();
        super::tick(
            &pool,
            &cfg,
            &slug_id,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &mut requests,
        )
        .await
        .expect("the skip is not an error");
        for app in ["app-blog", "app-shop"] {
            let touched = crate::db::last_request_us(&pool, app, "")
                .await
                .expect("clock readable")
                .expect("the burst touched this fleet");
            assert!(
                touched >= before.timestamp_micros(),
                "{app} is touched at the skip"
            );
            let mut conn = pool.acquire().await.expect("connection");
            let row = crate::db::get_app_hour(
                &mut conn,
                app,
                "",
                &super::hour_bucket((touched / 1_000_000) as i64),
            )
            .await
            .expect("read hour")
            .expect("the touch wrote the hour");
            assert_eq!(
                (row.requests, row.errors),
                (0, 0),
                "the burst stays uncounted for {app}"
            );
        }
        assert!(dim_counts(&pool).await.is_empty(), "and writes no dims");
        let offset = std::fs::read_to_string(dir.join("access-log.offset")).expect("offset");
        assert_eq!(
            offset.split(':').nth(1).and_then(|o| o.parse::<u64>().ok()),
            Some(0),
            "the oversized file is truncated in place after the skip"
        );
        assert_eq!(
            std::fs::metadata(&log).expect("log").len(),
            0,
            "and starts over empty"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The burst scan never holds more than one chunk plus one bounded line
    /// prefix: a reader that watches every read proves a 32 MiB burst
    /// streams through 64 KiB at a time and still attributes every fleet.
    #[tokio::test]
    async fn the_scan_is_bounded_for_a_large_burst() {
        use std::io::Write;
        struct Metered<R> {
            inner: R,
            max_read: usize,
        }
        impl<R: std::io::Read> std::io::Read for Metered<R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.max_read = self.max_read.max(buf.len());
                self.inner.read(buf)
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "noite-accesslog-bounded-{}",
            crate::models::new_id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let log = dir.join("access.log");
        let junk = "x".repeat(2048);
        let line = |host: &str| {
            format!(
                "{{\"request\":{{\"host\":\"{host}\",\"uri\":\"/\",\"method\":\"GET\",\"headers\":{{\"X-Junk\":[\"{junk}\"]}}}},\"status\":200,\"ts\":1.0}}\n"
            )
        };
        let mut out = std::io::BufWriter::new(std::fs::File::create(&log).expect("create"));
        while out.get_ref().metadata().expect("size").len() <= 32 * 1024 * 1024 {
            out.write_all(line("blog.localhost").as_bytes())
                .expect("write");
            out.write_all(line("shop.localhost").as_bytes())
                .expect("write");
        }
        out.flush().expect("flush");
        drop(out);
        let len = std::fs::metadata(&log).expect("log").len();
        assert!(len > 32 * 1024 * 1024, "the burst is really 32 MiB");
        let cfg = crate::config::config_for_tests();
        let slug_id = HashMap::from([
            ("blog".to_string(), "app-blog".to_string()),
            ("shop".to_string(), "app-shop".to_string()),
        ]);
        let mut metered = Metered {
            inner: std::fs::File::open(&log).expect("open"),
            max_read: 0,
        };
        let found = super::scan_skipped_hosts(
            &mut metered,
            len,
            &cfg,
            &slug_id,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect("the scan streams");
        assert_eq!(
            found,
            HashSet::from([
                ("app-blog".to_string(), String::new()),
                ("app-shop".to_string(), String::new()),
            ]),
            "every fleet in the burst is found"
        );
        assert!(
            metered.max_read <= super::SCAN_CHUNK_BYTES,
            "no single read exceeds the chunk: {}",
            metered.max_read
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An over-long line still attributes when its host sits in the prefix;
    /// an over-long garbage line and every malformed shape are ignored, and
    /// nothing here panics.
    #[test]
    fn oversized_and_malformed_lines_never_break_the_scan() {
        let cfg = crate::config::config_for_tests();
        let slug_id = HashMap::from([("blog".to_string(), "app-blog".to_string())]);
        let scan = |input: &[u8]| {
            let mut cursor = std::io::Cursor::new(input.to_vec());
            super::scan_skipped_hosts(
                &mut cursor,
                input.len() as u64,
                &cfg,
                &slug_id,
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
            )
            .expect("the scan never fails on content")
        };
        let blog = ("app-blog".to_string(), String::new());
        // A header-inflated line: the host is early, 200 KiB of junk follow.
        let fat = format!(
            "{{\"request\":{{\"host\":\"blog.localhost\",\"uri\":\"/\",\"headers\":{{\"X-Junk\":[\"{}\"]}}}}}}\n",
            "x".repeat(200 * 1024)
        );
        assert_eq!(
            scan(fat.as_bytes()),
            HashSet::from([blog.clone()]),
            "the host in the prefix still attributes"
        );
        // Same size, no host anywhere: ignored.
        let garbage = format!("{}\n", "y".repeat(200 * 1024));
        assert!(
            scan(garbage.as_bytes()).is_empty(),
            "oversized garbage is skipped"
        );
        // A line whose host starts on the far side of a chunk boundary still
        // attributes: the prefix carries across chunks.
        let mut split = vec![b'x'; super::SCAN_CHUNK_BYTES - 200];
        split.push(b'\n');
        split.extend_from_slice(b"{\"request\":{\"host\":\"blog.localhost\",\"uri\":\"/\"}}\n");
        assert_eq!(
            scan(&split),
            HashSet::from([blog.clone()]),
            "a host split across chunks attributes"
        );
        // Malformed shapes: truncated escape, control byte in the value,
        // empty host, non-UTF8 — all ignored, none panics.
        for bad in [
            "{\"request\":{\"host\":\"blog.localhost\\",
            "{\"request\":{\"host\":\"blo\ng.localhost\"}}",
            "{\"request\":{\"host\":\"\"}}",
            "{\"request\":{\"host\":\"\\ud800\"}}",
        ] {
            let mut line = bad.as_bytes().to_vec();
            line.push(b'\n');
            assert!(scan(&line).is_empty(), "malformed line ignored: {bad:?}");
        }
        // Non-UTF8 bytes where the host would be: ignored, not panicking.
        let mut binary = b"{\"request\":{\"host\":\"".to_vec();
        binary.extend_from_slice(&[0xff, 0xfe, b'"', b'}', b'}', b'\n']);
        assert!(scan(&binary).is_empty(), "non-UTF8 host ignored");
        // The host search takes the first occurrence; attacker header values
        // later in the line cannot reroute the attribution.
        let spoof = "{\"request\":{\"host\":\"blog.localhost\",\"headers\":{\"X-Evil\":[\"\\\"host\\\":\\\"shop.localhost\\\"\"]}}}\n";
        assert_eq!(
            scan(spoof.as_bytes()),
            HashSet::from([blog]),
            "the real host wins over a header value"
        );
        // A trailing partial line stays unread until its newline lands.
        let partial =
            b"{\"request\":{\"host\":\"blog.localhost\"}}\n{\"request\":{\"host\":\"blog.local"
                .to_vec();
        assert_eq!(
            {
                let mut cursor = std::io::Cursor::new(partial.clone());
                super::scan_skipped_hosts(
                    &mut cursor,
                    (partial.len() - 10) as u64,
                    &cfg,
                    &slug_id,
                    &HashMap::new(),
                    &HashMap::new(),
                    &HashMap::new(),
                )
                .expect("scan")
            },
            HashSet::from([("app-blog".to_string(), String::new())]),
            "only the whole line attributes; the partial tail stays unread"
        );
    }

    /// The scan reuses the consuming tail's attribution: tenant, environment,
    /// control and custom-domain hosts resolve the same way, and unknown
    /// hosts land nowhere.
    #[test]
    fn the_scan_reuses_tail_attribution() {
        let cfg = crate::config::config_for_tests();
        let slug_id = HashMap::from([
            ("blog".to_string(), "app-blog".to_string()),
            ("blog.feature".to_string(), "app-blog".to_string()),
        ]);
        let slug_env = HashMap::from([("blog.feature".to_string(), "env-1".to_string())]);
        let domains = HashMap::from([("example.com".to_string(), "app-blog".to_string())]);
        let flat = crate::edge::preview_auth::flat_preview_hostname(
            "blog",
            "app-blog",
            "refs/heads/feature",
            "localhost",
        );
        let flat_hosts =
            HashMap::from([(flat.clone(), ("app-blog".to_string(), "env-1".to_string()))]);
        let attribute = |host: &str| {
            super::attribute_host(host, &cfg, &slug_id, &slug_env, &domains, &flat_hosts)
        };
        assert_eq!(
            attribute("blog.localhost"),
            Some(("app-blog".to_string(), String::new()))
        );
        assert_eq!(
            attribute("feature.blog.localhost"),
            Some(("app-blog".to_string(), "env-1".to_string()))
        );
        assert_eq!(
            attribute("example.com"),
            Some(("app-blog".to_string(), String::new()))
        );
        assert_eq!(
            attribute(&flat),
            Some(("app-blog".to_string(), "env-1".to_string())),
            "the canonical flat host attributes to its own environment"
        );
        // The edge normalizes a trailing dot before matching; the same
        // normalized host must take the tenant, environment and custom
        // routes, not the flat fallback.
        for host in [
            "blog.localhost.".to_string(),
            "blog.localhost.:9443".to_string(),
        ] {
            assert_eq!(
                attribute(&host),
                Some(("app-blog".to_string(), String::new())),
                "the dotted tenant host is production: {host}"
            );
        }
        assert_eq!(
            attribute("feature.blog.localhost."),
            Some(("app-blog".to_string(), "env-1".to_string()))
        );
        assert_eq!(
            attribute("example.com."),
            Some(("app-blog".to_string(), String::new()))
        );
        // No control plane is served: the bare base is no fleet's traffic.
        assert_eq!(attribute("localhost"), None);
        assert_eq!(attribute("unknown.localhost"), None);
        assert_eq!(attribute("ghost.blog.localhost"), None);
    }

    /// The flat preview host resolves only by exact hostname: the canonical
    /// host of a real environment row lands on that environment's own
    /// (app, environment) rows, while an unknown hash or another project's
    /// host is no fleet's traffic.
    #[test]
    fn flat_preview_hosts_attribute_by_exact_hostname() {
        let cfg = crate::config::config_for_tests();
        let slug_id = HashMap::from([
            ("blog".to_string(), "app-blog".to_string()),
            ("blog.feature".to_string(), "app-blog".to_string()),
        ]);
        let slug_env = HashMap::from([("blog.feature".to_string(), "env-1".to_string())]);
        let flat = crate::edge::preview_auth::flat_preview_hostname(
            "blog",
            "app-blog",
            "refs/heads/feature",
            "localhost",
        );
        let flat_hosts =
            HashMap::from([(flat.clone(), ("app-blog".to_string(), "env-1".to_string()))]);
        let attribute = |host: &str| {
            super::attribute_host(
                host,
                &cfg,
                &slug_id,
                &slug_env,
                &HashMap::new(),
                &flat_hosts,
            )
        };
        assert_eq!(
            attribute(&flat),
            Some(("app-blog".to_string(), "env-1".to_string())),
            "the canonical flat host carries its own environment id"
        );
        // Port, case and a trailing dot normalize as the edge normalizes.
        assert_eq!(
            attribute(&format!("{flat}:9443")),
            Some(("app-blog".to_string(), "env-1".to_string()))
        );
        assert_eq!(
            attribute(&format!("{flat}.").to_uppercase()),
            Some(("app-blog".to_string(), "env-1".to_string()))
        );
        // An unknown hash of the same project is unrouted.
        let unknown = crate::edge::preview_auth::flat_preview_hostname(
            "blog",
            "app-blog",
            "refs/heads/nope",
            "localhost",
        );
        assert_eq!(attribute(&unknown), None);
        // Another project's flat host is not this project's traffic.
        let sibling = crate::edge::preview_auth::flat_preview_hostname(
            "shop",
            "app-shop",
            "refs/heads/feature",
            "localhost",
        );
        assert_eq!(attribute(&sibling), None);
        // The legacy two-level host keeps working beside it.
        assert_eq!(
            attribute("feature.blog.localhost"),
            Some(("app-blog".to_string(), "env-1".to_string()))
        );
    }

    /// A fleet-served flat preview request updates that environment's own
    /// counters and idle clock. Regression guard: the single-label host used
    /// to parse as a production slug, find no app, and be dropped, so a
    /// preview serving real traffic looked idle and parked.
    #[tokio::test]
    async fn a_flat_preview_request_updates_its_environment() {
        let dir =
            std::env::temp_dir().join(format!("noite-accesslog-flat-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let log = dir.join("access.log");
        let ts = 1_800_000_000.0f64;
        let flat = crate::edge::preview_auth::flat_preview_hostname(
            "blog",
            "app-id",
            "refs/heads/feature",
            "localhost",
        );
        let unknown = crate::edge::preview_auth::flat_preview_hostname(
            "blog",
            "app-id",
            "refs/heads/nope",
            "localhost",
        );
        let sibling = crate::edge::preview_auth::flat_preview_hostname(
            "shop",
            "app-shop",
            "refs/heads/feature",
            "localhost",
        );
        let fleet = "127.0.0.1:20021";
        let lines = [
            served_line(&flat, 200, ts, Some(fleet), Some(fleet), false),
            served_line(&unknown, 200, ts + 1.0, Some(fleet), Some(fleet), false),
            served_line(&sibling, 200, ts + 2.0, Some(fleet), Some(fleet), false),
        ];
        std::fs::write(&log, lines.concat()).expect("write log");
        let mut cfg = crate::config::config_for_tests();
        cfg.caddy_access_log = log.display().to_string();
        let pool = crate::db::connect(&format!(
            "sqlite:{}?mode=rwc",
            dir.join("noite.sqlite").display()
        ))
        .await
        .expect("file db");
        let slug_id = HashMap::from([("blog".to_string(), "app-id".to_string())]);
        let slug_env = HashMap::from([("blog.feature".to_string(), "env-1".to_string())]);
        let flat_hosts =
            HashMap::from([(flat.clone(), ("app-id".to_string(), "env-1".to_string()))]);
        let mut requests = RequestIndex::default();
        super::tick(
            &pool,
            &cfg,
            &slug_id,
            &slug_env,
            &HashMap::new(),
            &flat_hosts,
            &mut requests,
        )
        .await
        .expect("tick consumes the log");
        let mut conn = pool.acquire().await.expect("connection");
        let row =
            crate::db::get_app_hour(&mut conn, "app-id", "env-1", &super::hour_bucket(ts as i64))
                .await
                .expect("read hour")
                .expect("the flat line created the environment's hour");
        assert_eq!(row.requests, 1, "only the own flat host counts");
        assert_eq!(
            row.last_request_us,
            ts as i64 * 1_000_000,
            "the environment's idle clock moved"
        );
        assert!(
            crate::db::get_app_hour(&mut conn, "app-id", "", &super::hour_bucket(ts as i64))
                .await
                .expect("read production hour")
                .is_none(),
            "a preview request never counts as production traffic"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two environment rows rendering one flat hostname (one live, one
    /// parked — ownership is decided over the whole routed inventory) make it
    /// ambiguous: the edge publishes one winner, so no project's counters may
    /// claim it. An active-only index would have attributed the served line to
    /// the live row, double-reading the logged request.
    #[tokio::test]
    async fn an_ambiguous_flat_host_never_counts() {
        let cfg = crate::config::config_for_tests();
        let live = crate::edge::preview_auth::FlatHostEnv {
            slug: "blog",
            app_id: "app-blog",
            environment_id: "env-live",
            git_ref: "refs/heads/feature",
        };
        let parked = crate::edge::preview_auth::FlatHostEnv {
            environment_id: "env-parked",
            ..live
        };
        let host = crate::edge::preview_auth::flat_preview_hostname(
            live.slug,
            live.app_id,
            live.git_ref,
            "localhost",
        );
        let flat_hosts =
            crate::edge::preview_auth::unique_flat_hosts(&[live, parked], &cfg.tenant_bases());
        assert!(
            flat_hosts.is_empty(),
            "a duplicate row leaves the hostname without an owner, telemetry fleet or not"
        );

        let dir = std::env::temp_dir().join(format!(
            "noite-accesslog-ambiguous-{}",
            crate::models::new_id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let log = dir.join("access.log");
        let ts = 1_800_000_000.0f64;
        let fleet = "127.0.0.1:20021";
        std::fs::write(
            &log,
            served_line(&host, 200, ts, Some(fleet), Some(fleet), false),
        )
        .expect("write log");
        let mut cfg = crate::config::config_for_tests();
        cfg.caddy_access_log = log.display().to_string();
        let pool = crate::db::connect(&format!(
            "sqlite:{}?mode=rwc",
            dir.join("noite.sqlite").display()
        ))
        .await
        .expect("file db");
        let slug_id = HashMap::from([(live.app_id.to_string(), live.app_id.to_string())]);
        let slug_env = HashMap::from([
            ("blog.live".to_string(), live.environment_id.to_string()),
            ("blog.parked".to_string(), parked.environment_id.to_string()),
        ]);
        let mut requests = RequestIndex::default();
        super::tick(
            &pool,
            &cfg,
            &slug_id,
            &slug_env,
            &HashMap::new(),
            &flat_hosts,
            &mut requests,
        )
        .await
        .expect("tick consumes the log");
        let mut conn = pool.acquire().await.expect("connection");
        for env in [live.environment_id, parked.environment_id] {
            assert!(
                crate::db::get_app_hour(
                    &mut conn,
                    live.app_id,
                    env,
                    &super::hour_bucket(ts as i64)
                )
                .await
                .expect("read hour")
                .is_none(),
                "an ambiguous flat host counts for nobody ({env})"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A malformed authority can never name a served DNS host: a leading
    /// dot, repeated terminal dots, an extra colon or embedded whitespace
    /// must fail closed instead of being trimmed/collapsed onto a real
    /// tenant, custom or flat route.
    #[test]
    fn malformed_logged_hosts_never_attribute() {
        let cfg = crate::config::config_for_tests();
        let slug_id = HashMap::from([("blog".to_string(), "app-blog".to_string())]);
        let domains = HashMap::from([("example.com".to_string(), "app-blog".to_string())]);
        let flat = crate::edge::preview_auth::flat_preview_hostname(
            "blog",
            "app-blog",
            "refs/heads/feature",
            "localhost",
        );
        let flat_hosts =
            HashMap::from([(flat.clone(), ("app-blog".to_string(), "env-1".to_string()))]);
        let attribute = |host: &str| {
            super::attribute_host(host, &cfg, &slug_id, &HashMap::new(), &domains, &flat_hosts)
        };
        // The valid single trailing dot still resolves (with port, case).
        assert_eq!(
            attribute("BLOG.LocalHost.:9443"),
            Some(("app-blog".to_string(), String::new()))
        );
        for bad in [
            ".blog.localhost".to_string(),
            "blog.localhost..".to_string(),
            "blog.localhost:80:90".to_string(),
            " blog.localhost".to_string(),
            "blog.localhost ".to_string(),
            "blog .localhost".to_string(),
            "\tblog.localhost".to_string(),
            ".example.com".to_string(),
            "example.com..".to_string(),
            "example.com:80:90".to_string(),
            format!(".{flat}"),
            format!("{flat}.."),
            format!("{flat}:80:90"),
        ] {
            assert_eq!(
                attribute(&bad),
                None,
                "malformed authority never attributes: {bad:?}"
            );
        }
    }

    /// On a host collision the edge's owner keeps the traffic: a tenant slug
    /// or a verified custom domain that spells a preview's flat host
    /// attributes to that owner, never to the environment behind the flat
    /// hostname.
    #[test]
    fn flat_preview_host_collisions_keep_the_edge_owner() {
        let cfg = crate::config::config_for_tests();
        let flat = crate::edge::preview_auth::flat_preview_hostname(
            "victim",
            "app-victim",
            "refs/heads/feat",
            "localhost",
        );
        let label = flat
            .strip_suffix(".localhost")
            .expect("flat host under the base");
        let slug_env = HashMap::from([("victim.feat".to_string(), "env-victim".to_string())]);
        let flat_hosts = HashMap::from([(
            flat.clone(),
            ("app-victim".to_string(), "env-victim".to_string()),
        )]);
        let attribute =
            |host: &str, slug_id: &HashMap<String, String>, domains: &HashMap<String, String>| {
                super::attribute_host(host, &cfg, slug_id, &slug_env, domains, &flat_hosts)
            };
        // No collision: the preview owns its host.
        assert_eq!(
            attribute(
                &flat,
                &HashMap::from([("victim".to_string(), "app-victim".to_string())]),
                &HashMap::new()
            ),
            Some(("app-victim".to_string(), "env-victim".to_string()))
        );
        // A tenant slug spelling the flat label keeps the host, as the edge
        // table gives tenant routes priority. The edge normalizes a trailing
        // dot before matching, so the dotted request must take the same route
        // instead of falling through to the preview.
        let hijack = HashMap::from([
            ("victim".to_string(), "app-victim".to_string()),
            (label.to_string(), "app-hijack".to_string()),
        ]);
        for host in [flat.clone(), format!("{flat}."), format!("{flat}.:9443")] {
            assert_eq!(
                attribute(&host, &hijack, &HashMap::new()),
                Some(("app-hijack".to_string(), String::new())),
                "the tenant keeps a dotted request host: {host}"
            );
        }
        // A verified custom domain on the same host wins the same way,
        // trailing dot included.
        let domains = HashMap::from([(flat.clone(), "app-custom".to_string())]);
        for host in [flat.clone(), format!("{flat}."), format!("{flat}.:9443")] {
            assert_eq!(
                attribute(
                    &host,
                    &HashMap::from([("victim".to_string(), "app-victim".to_string())]),
                    &domains
                ),
                Some(("app-custom".to_string(), String::new())),
                "the custom owner keeps a dotted request host: {host}"
            );
        }
    }

    /// The burst scan attributes exactly the fleets the consuming tail would
    /// count, flat preview hosts included: a skipped line still touches that
    /// environment's idle clock, an unknown hash touches nothing.
    #[test]
    fn the_burst_scan_agrees_on_flat_preview_fleets() {
        let cfg = crate::config::config_for_tests();
        let slug_id = HashMap::from([("blog".to_string(), "app-blog".to_string())]);
        let slug_env = HashMap::from([("blog.feature".to_string(), "env-1".to_string())]);
        let flat = crate::edge::preview_auth::flat_preview_hostname(
            "blog",
            "app-blog",
            "refs/heads/feature",
            "localhost",
        );
        let flat_hosts =
            HashMap::from([(flat.clone(), ("app-blog".to_string(), "env-1".to_string()))]);
        let scan = |line: &str| {
            let mut cursor = std::io::Cursor::new(line.as_bytes().to_vec());
            super::scan_skipped_hosts(
                &mut cursor,
                line.len() as u64,
                &cfg,
                &slug_id,
                &slug_env,
                &HashMap::new(),
                &flat_hosts,
            )
            .expect("scan")
        };
        let line = |host: &str| format!("{{\"request\":{{\"host\":\"{host}\",\"uri\":\"/\"}}}}\n");
        assert_eq!(
            scan(&line(&flat)),
            HashSet::from([("app-blog".to_string(), "env-1".to_string())])
        );
        let unknown = crate::edge::preview_auth::flat_preview_hostname(
            "blog",
            "app-blog",
            "refs/heads/nope",
            "localhost",
        );
        assert!(scan(&line(&unknown)).is_empty());
    }

    #[test]
    fn offset_resets_on_rotation_and_shrink_but_not_on_growth() {
        let at = OffsetState::At { ino: 9, off: 40 };
        assert_eq!(at.resolved(9, 100), at);
        assert_eq!(at.resolved(10, 100), OffsetState::Fresh.resolved(10, 100));
        assert_eq!(at.resolved(9, 10), OffsetState::At { ino: 9, off: 0 });
        // A corrupt or missing sidecar reads as fresh.
        let dir = std::env::temp_dir().join(format!("noite-offset-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("offset");
        std::fs::write(&path, "garbage").expect("write");
        assert_eq!(OffsetState::read(&path), OffsetState::Fresh);
        OffsetState::At { ino: 4, off: 12 }
            .persist(&path)
            .expect("persist");
        assert_eq!(
            OffsetState::read(&path),
            OffsetState::At { ino: 4, off: 12 }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One fleet-served line helper with caller-chosen UA, referrer and path.
    fn dim_line(ua: &str, referer: &str, uri: &str, ts: f64) -> String {
        let v = serde_json::json!({
            "request": {
                "host": "blog.localhost",
                "uri": uri,
                "method": "GET",
                "headers": {"User-Agent": [ua], "Referer": [referer]},
            },
            "status": 200,
            "ts": ts,
            "duration": 0.012,
            "noite_upstream": "127.0.0.1:9001",
            "noite_edge_upstream": "127.0.0.1:9001",
        });
        format!("{v}\n")
    }

    async fn dim_test_pool(dir: &std::path::Path) -> (crate::config::Config, sqlx::SqlitePool) {
        let mut cfg = crate::config::config_for_tests();
        cfg.caddy_access_log = dir.join("access.log").display().to_string();
        let pool = crate::db::connect(&format!(
            "sqlite:{}?mode=rwc",
            dir.join("noite.sqlite").display()
        ))
        .await
        .expect("file db");
        (cfg, pool)
    }

    async fn tick_one(pool: &sqlx::SqlitePool, cfg: &crate::config::Config) {
        let mut slug_id = HashMap::new();
        slug_id.insert("blog".to_string(), "app-id".to_string());
        let mut requests = RequestIndex::default();
        super::tick(
            pool,
            cfg,
            &slug_id,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &mut requests,
        )
        .await
        .expect("tick consumes the log");
    }

    async fn dim_counts(pool: &sqlx::SqlitePool) -> Vec<(String, String, i64)> {
        sqlx::query_as(
            "SELECT kind, value, requests FROM metrics.app_hour_dim ORDER BY kind, value",
        )
        .fetch_all(pool)
        .await
        .expect("read dims")
    }

    /// One served line increments the hourly counter and all four breakdown
    /// dimensions in the same transaction: the fleet-served population is
    /// exactly the request counter's.
    #[tokio::test]
    async fn one_served_line_counts_requests_and_all_four_dims() {
        let dir =
            std::env::temp_dir().join(format!("noite-accesslog-dims-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let (cfg, pool) = dim_test_pool(&dir).await;
        std::fs::write(
            dir.join("access.log"),
            dim_line(
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Chrome/131.0.0.0 Safari/537.36",
                "https://www.google.com/search?q=noite",
                "/pricing?plan=team",
                1_767_225_600.0,
            ),
        )
        .expect("write log");
        tick_one(&pool, &cfg).await;
        let mut conn = pool.acquire().await.expect("connection");
        let row =
            crate::db::get_app_hour(&mut conn, "app-id", "", &super::hour_bucket(1_767_225_600))
                .await
                .expect("read hour")
                .expect("the served line created the hour");
        assert_eq!(row.requests, 1);
        assert_eq!(
            dim_counts(&pool).await,
            vec![
                ("browser".to_string(), "Chrome".to_string(), 1),
                ("os".to_string(), "macOS".to_string(), 1),
                ("path".to_string(), "/pricing".to_string(), 1),
                ("referrer".to_string(), "Google".to_string(), 1),
            ],
            "browser, os, query-less path and named referrer count once"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Edge-answered lines add no dims: the breakdown shares the request
    /// counter's fleet-served population, not the edge-wide one.
    #[tokio::test]
    async fn edge_answered_lines_add_no_dims() {
        let dir = std::env::temp_dir().join(format!(
            "noite-accesslog-edge-dims-{}",
            crate::models::new_id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let (mut cfg, pool) = dim_test_pool(&dir).await;
        cfg.caddy_api_upstream = "127.0.0.1:9000".into();
        let fleet = "127.0.0.1:9001";
        let api = "127.0.0.1:9000";
        let lines = [
            served_line("blog.localhost", 308, 1_767_225_600.0, None, None, false),
            served_line(
                "blog.localhost",
                401,
                1_767_225_600.0,
                Some(api),
                Some(fleet),
                false,
            ),
            served_line(
                "blog.localhost",
                429,
                1_767_225_600.0,
                None,
                Some(fleet),
                false,
            ),
            served_line(
                "blog.localhost",
                503,
                1_767_225_600.0,
                Some(fleet),
                Some(fleet),
                true,
            ),
            served_line(
                "blog.localhost",
                200,
                1_767_225_605.0,
                Some(api),
                Some(api),
                false,
            ),
        ];
        std::fs::write(dir.join("access.log"), lines.concat()).expect("write log");
        tick_one(&pool, &cfg).await;
        assert!(
            dim_counts(&pool).await.is_empty(),
            "no line a fleet answered, no dims"
        );
        assert!(
            crate::db::list_app_metrics(&pool, "app-id", "", "1970-01-01T00:00:00Z")
                .await
                .expect("read")
                .is_empty(),
            "and no counter row either"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failed dimension write leaves neither the counter nor the dims: the
    /// line's rows commit together, so the retried line counts exactly once.
    #[tokio::test]
    async fn a_failed_dim_write_leaves_neither_counter_nor_dims() {
        let dir = std::env::temp_dir().join(format!(
            "noite-accesslog-dim-boom-{}",
            crate::models::new_id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let (cfg, pool) = dim_test_pool(&dir).await;
        std::fs::write(
            dir.join("access.log"),
            dim_line("curl/8.18.0", "", "/ok", 1_767_225_600.0),
        )
        .expect("write log");
        sqlx::query(
            "CREATE TRIGGER metrics.boom_dim BEFORE INSERT ON app_hour_dim \
             BEGIN SELECT RAISE(ABORT, 'injected'); END",
        )
        .execute(&pool)
        .await
        .expect("trigger");
        let mut slug_id = HashMap::new();
        slug_id.insert("blog".to_string(), "app-id".to_string());
        let mut requests = RequestIndex::default();
        super::tick(
            &pool,
            &cfg,
            &slug_id,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &mut requests,
        )
        .await
        .expect_err("the dim write fails");
        assert!(
            crate::db::list_app_metrics(&pool, "app-id", "", "1970-01-01T00:00:00Z")
                .await
                .expect("read")
                .is_empty(),
            "the counter rolls back with the dims"
        );
        assert!(dim_counts(&pool).await.is_empty());
        sqlx::query("DROP TRIGGER metrics.boom_dim")
            .execute(&pool)
            .await
            .expect("drop trigger");
        super::tick(
            &pool,
            &cfg,
            &slug_id,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &mut requests,
        )
        .await
        .expect("retry succeeds");
        let rows = crate::db::list_app_metrics(&pool, "app-id", "", "1970-01-01T00:00:00Z")
            .await
            .expect("read");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].requests, 1, "the retried line counts once");
        assert_eq!(
            dim_counts(&pool).await,
            vec![
                ("browser".to_string(), "CLI".to_string(), 1),
                ("os".to_string(), "Other".to_string(), 1),
                ("path".to_string(), "/ok".to_string(), 1),
                ("referrer".to_string(), "Direct".to_string(), 1),
            ],
            "empty os reads as Other, empty referrer as Direct"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `ref_source` never leaks a path or query: named sources by name, an
    /// empty referrer as Direct, everything else as its bare lowercase host.
    #[test]
    fn ref_source_names_sources_and_hides_paths() {
        assert_eq!(super::ref_source(""), "Direct");
        assert_eq!(super::ref_source("   "), "Direct");
        assert_eq!(
            super::ref_source("https://www.google.com/search?q=noite"),
            "Google"
        );
        assert_eq!(super::ref_source("https://google.co.uk/"), "Google");
        assert_eq!(
            super::ref_source("http://m.facebook.com/post/1?x=2"),
            "Facebook"
        );
        assert_eq!(super::ref_source("https://x.com/a/b?c=d"), "X");
        assert_eq!(
            super::ref_source("https://blog.example.com/post?token=abc"),
            "blog.example.com"
        );
        assert_eq!(
            super::ref_source("https://example.com:8080/a"),
            "example.com"
        );
        assert_eq!(
            super::ref_source("HTTPS://WWW.YOUTUBE.COM/watch?v=x"),
            "YouTube"
        );
        assert_eq!(
            super::ref_source("https://user:pass@internal.example.org:8443/a?b=c#d"),
            "internal.example.org"
        );
    }

    /// Traffic rows ride the served line's transaction: a verified
    /// `client_ip` becomes exactly one visitor hash (never the raw IP),
    /// a loopback `client_ip` records the pageview but no visitor, and
    /// a rerun tick consumes nothing twice.
    #[tokio::test]
    async fn served_lines_record_traffic_visitors_once() {
        let dir = std::env::temp_dir().join(format!(
            "noite-accesslog-traffic-{}",
            crate::models::new_id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let (cfg, pool) = dim_test_pool(&dir).await;
        let line = |client_ip: &str, uri: &str, ts: f64| {
            let v = serde_json::json!({
                "request": {
                    "host": "blog.localhost",
                    "uri": uri,
                    "method": "GET",
                    "client_ip": client_ip,
                    "headers": {
                        "User-Agent": ["Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Chrome/131.0.0.0 Safari/537.36"],
                        "Referer": ["https://www.google.com/search?q=noite"],
                        "Sec-Fetch-Dest": ["document"],
                        "Cf-Ipcountry": ["DE"],
                    },
                },
                "status": 200,
                "ts": ts,
                "duration": 0.012,
                "noite_upstream": "127.0.0.1:9001",
                "noite_edge_upstream": "127.0.0.1:9001",
            });
            format!("{v}\n")
        };
        std::fs::write(
            dir.join("access.log"),
            format!(
                "{}{}",
                line("203.0.113.9", "/pricing?utm_source=Spring", 1_767_225_600.0),
                line("127.0.0.1", "/pricing", 1_767_225_605.0),
            ),
        )
        .expect("write log");
        tick_one(&pool, &cfg).await;
        tick_one(&pool, &cfg).await;
        let (pageviews,): (i64,) = sqlx::query_as(
            "SELECT SUM(pageviews) FROM metrics.traffic_pageview_hour \
             WHERE app_id = 'app-id' AND dim = 'total'",
        )
        .fetch_one(&pool)
        .await
        .expect("traffic total");
        assert_eq!(
            pageviews, 2,
            "both document GETs are pageviews, rerun adds none"
        );
        let visitors: Vec<(String, i64)> = sqlx::query_as(
            "SELECT scope, COUNT(DISTINCT visitor_hash) FROM metrics.traffic_visitor \
             WHERE app_id = 'app-id' GROUP BY scope ORDER BY scope",
        )
        .fetch_all(&pool)
        .await
        .expect("visitors");
        assert_eq!(
            visitors,
            vec![("pageview".to_string(), 1), ("request".to_string(), 1)],
            "only the verified public client_ip becomes a visitor hash"
        );
        let (raw_ip_rows,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM metrics.traffic_visitor \
             WHERE visitor_hash LIKE '%203.0.113.9%'",
        )
        .fetch_one(&pool)
        .await
        .expect("no raw ip");
        assert_eq!(raw_ip_rows, 0, "the raw IP is never persisted");
        let country: String = sqlx::query_scalar(
            "SELECT key FROM metrics.traffic_pageview_hour WHERE app_id='app-id' AND dim='country' LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .expect("country");
        assert_eq!(
            country,
            crate::db::traffic::UNKNOWN_COUNTRY,
            "an untrusted header cannot attest country"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Void visit analytics counts only HTML document responses (or a 304
    /// whose Accept includes HTML), reading `resp_headers.Content-Type` from
    /// the Caddy access line: PDFs/JSON downloads are not document views.
    #[tokio::test]
    async fn visit_analytics_requires_an_html_response() {
        let dir = std::env::temp_dir().join(format!(
            "noite-accesslog-visits-{}",
            crate::models::new_id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let (cfg, pool) = dim_test_pool(&dir).await;
        let line = |uri: &str, status: i64, accept: &str, content_type: Option<&str>, ts: f64| {
            let mut v = serde_json::json!({
                "request": {
                    "host": "blog.localhost",
                    "uri": uri,
                    "method": "GET",
                    "client_ip": "203.0.113.9",
                    "headers": {
                        "User-Agent": ["Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Chrome/131.0.0.0 Safari/537.36"],
                        "Sec-Fetch-Dest": ["document"],
                        "Accept": [accept],
                    },
                },
                "status": status,
                "ts": ts,
                "duration": 0.01,
                "noite_upstream": "127.0.0.1:9001",
                "noite_edge_upstream": "127.0.0.1:9001",
            });
            if let Some(content_type) = content_type {
                v["resp_headers"] = serde_json::json!({
                    "Content-Type": [content_type],
                });
            }
            format!("{v}\n")
        };
        std::fs::write(
            dir.join("access.log"),
            format!(
                "{}{}{}{}{}",
                line(
                    "/page",
                    200,
                    "text/html",
                    Some("text/html; charset=utf-8"),
                    1_767_225_600.0
                ),
                line(
                    "/report.pdf",
                    200,
                    "text/html",
                    Some("application/pdf"),
                    1_767_225_601.0
                ),
                line(
                    "/api/data",
                    200,
                    "text/html",
                    Some("application/json; charset=utf-8"),
                    1_767_225_602.0
                ),
                line(
                    "/page",
                    304,
                    "text/html,application/xhtml+xml",
                    None,
                    1_767_225_603.0
                ),
                line("/page", 304, "application/json", None, 1_767_225_604.0),
            ),
        )
        .expect("write log");
        tick_one(&pool, &cfg).await;
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT path, SUM(views) FROM metrics.traffic_visit_hour \
             WHERE app_id = 'app-id' AND kind = 'document' GROUP BY path ORDER BY path",
        )
        .fetch_all(&pool)
        .await
        .expect("visit rows");
        assert_eq!(
            rows,
            vec![("/page".to_string(), 2)],
            "only HTML 200 and HTML-Accept 304 are document views"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod env_tests {
    use super::*;

    fn line(host: &str) -> String {
        serde_json::json!({
            "request": {
                "host": host,
                "uri": "/about?x=1",
                "method": "GET",
                "headers": {"User-Agent": ["curl/8.18.0"], "Referer": [""]},
            },
            "status": 200,
            "ts": 1_767_225_600.0,
            "traceID": "4bf92f3577b34da6a3ce929d0e0e4736",
        })
        .to_string()
    }

    /// A verified custom domain is the app's own traffic: the edge serves it,
    /// so its requests must count (and keep the idle clock honest). An
    /// unverified or unknown host still lands nowhere.
    #[test]
    fn custom_domains_attribute_to_their_app() {
        let cfg = crate::config::config_for_tests();
        let slug_id = HashMap::from([("blog".to_string(), "app1".to_string())]);
        let domains = HashMap::from([
            ("example.com".to_string(), "app1".to_string()),
            ("www.example.com".to_string(), "app1".to_string()),
        ]);
        let custom = parse_line(
            &line("example.com"),
            &cfg,
            &slug_id,
            &HashMap::new(),
            &domains,
            &HashMap::new(),
        )
        .expect("custom host parses");
        assert_eq!(custom.app_id, "app1");
        assert_eq!(custom.environment_id, "");
        let ported = parse_line(
            &line("WWW.Example.COM:443"),
            &cfg,
            &slug_id,
            &HashMap::new(),
            &domains,
            &HashMap::new(),
        )
        .expect("case and port do not matter");
        assert_eq!(ported.app_id, "app1");
        assert!(
            parse_line(
                &line("pending.example.org"),
                &cfg,
                &slug_id,
                &HashMap::new(),
                &domains,
                &HashMap::new(),
            )
            .is_none(),
            "an unverified host is dropped, never guessed"
        );
    }

    /// An environment host attributes to the environment's own (app,
    /// environment) rows; a tenant host stays production; an unknown
    /// label is dropped, never mis-keyed onto the app.
    #[test]
    fn environment_hosts_attribute_to_the_environment() {
        let cfg = crate::config::config_for_tests();
        let slug_id = HashMap::from([
            ("blog".to_string(), "app1".to_string()),
            ("blog.feature".to_string(), "app1".to_string()),
        ]);
        let slug_env = HashMap::from([("blog.feature".to_string(), "env-1".to_string())]);
        let env = parse_line(
            &line("feature.blog.localhost"),
            &cfg,
            &slug_id,
            &slug_env,
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect("env host parses");
        assert_eq!(env.app_id, "app1");
        assert_eq!(env.environment_id, "env-1");
        assert_eq!(
            env.trace.as_ref().map(|(_, ctx)| ctx.path.as_str()),
            Some("/about"),
            "the error join keeps the query-less path"
        );
        let prod = parse_line(
            &line("blog.localhost"),
            &cfg,
            &slug_id,
            &slug_env,
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect("tenant host parses");
        assert_eq!(prod.app_id, "app1");
        assert_eq!(prod.environment_id, "");
        assert!(
            parse_line(
                &line("ghost.blog.localhost"),
                &cfg,
                &slug_id,
                &slug_env,
                &HashMap::new(),
                &HashMap::new(),
            )
            .is_none(),
            "an unknown label is dropped, never production"
        );
        assert!(
            parse_line(
                &line("feature.blog.localhost"),
                &cfg,
                &slug_id,
                &HashMap::new(),
                &HashMap::new(),
                &HashMap::new(),
            )
            .is_none(),
            "an environment with no fleet key is dropped"
        );
    }
}
