//! Visit analytics storage for the stock `void` CLI (`void project analytics`).
//!
//! Void counts page views server-side from request headers (no script or
//! cookie): a successful GET document navigation (an HTML response, or a 304
//! with an HTML `Accept`) excluding prefetches and upright monitors. It
//! records the query-less path, host, referrer host, country, device, browser,
//! recognized bot name and the raw user agent (bounded to Void's 512 bytes).
//! This module ports that classification (including Void's curated bot table
//! so bot labels and categories match `@void/edge/visit-analytics`) and
//! stores one aggregated row per view cell in `metrics.traffic_visit_hour`.
//!
//! Cardinality is bounded per `(app, environment, UTC hour)`, like the hourly
//! breakdown caps elsewhere, so a flood in one hour cannot exhaust a whole
//! day's budget and a hostile or long-tail site cannot grow the table without
//! bound:
//!
//! - [`MAX_VISIT_KEYS_PER_DIM`] (100) distinct values each for `host`,
//!   `path`, `referrer` and `user_agent`; later values fold into
//!   [`OTHER_KEY`] `(other)`. The accepted keys are tracked in
//!   `metrics.traffic_visit_key` (keyed by hour) so the check is a
//!   primary-key probe.
//! - [`MAX_VISIT_CELLS_PER_HOUR`] (500) distinct cells per hour; once reached,
//!   new cells fold into one coarse `(other)` row per `(kind, traffic)`
//!   (bot rows also fold their label/group to `Other bot`/`other`).
//! - Bot labels come from the curated parser table (bounded), countries are
//!   2-letter codes, and device/browser are fixed labels.
//!
//! Worst-case storage is bounded by the caps above: <= 100*4 key rows and
//! 500*24 = 12k cell rows per app/day, each cell at most the 512-byte
//! path/user-agent caps.
//!
//! The raw user agent is the only visitor-controlled string stored verbatim
//! (truncated to 512 bytes) — that is what `--by ua` groups by. It never
//! leaves the database except through the granted analytics routes.
//!
//! Writes ride the access-log transaction (`crate::telemetry::accesslog::apply_line`) for
//! served requests (plus browser beacons for SPA navigations) and only while
//! the project's analytics switch (`project_browser_telemetry`) is on. Reads
//! are production-only (`environment_id = ''`), matching Void, which excludes
//! preview deployments from page views.
//!
//! Beacon `nav` rows carry residual trust: the edge beacon's same-host proof
//! and forwarded visitor headers (`Origin`, `Sec-Fetch-Site`, `User-Agent`,
//! `Sec-CH-UA`) are visitor-controlled. [`record_beacon_nav`] therefore only
//! accepts a nav whose path was already served as a document view for the app
//! that UTC day, and it never registers new `host`/`referrer`/`user_agent`
//! dimension keys (unknown values fold into `(other)`). A forger can still
//! inflate views of an already-served path, but cannot mint arbitrary paths or
//! spend a dimension's key budget. Beacon navs also carry no country: the
//! beacon intake has no peer-IP trust context for `Cf-Ipcountry` (unlike the
//! Caddy access log), so country stays empty for them.

use chrono::{DateTime, Utc};
use sqlx::{SqliteConnection, SqlitePool};

/// Longest query-less path kept, in bytes (Void's own limit is 512).
pub const MAX_VISIT_PATH_BYTES: usize = 512;
/// Longest raw user agent kept, in bytes (`MAX_USER_AGENT_BYTES` in Void).
pub const MAX_VISIT_UA_BYTES: usize = 512;
/// Longest host or referrer host kept, in bytes.
pub const MAX_VISIT_HOST_BYTES: usize = 256;
/// Distinct values kept per (app, environment, hour, dimension).
pub const MAX_VISIT_KEYS_PER_DIM: i64 = 100;
/// Distinct cells kept per (app, environment, hour).
pub const MAX_VISIT_CELLS_PER_HOUR: i64 = 500;
/// Overflow bucket for capped dimensions and cells.
pub const OTHER_KEY: &str = "(other)";

/// One script-free page view's classified fields. Static labels come from
/// the curated parser table; everything else is already normalized/truncated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisitView {
    /// Normalized request host (lowercase, no port or trailing dot).
    pub host: String,
    /// Query-less path, bounded to [`MAX_VISIT_PATH_BYTES`].
    pub path: String,
    /// `document` (HTML page load) or `nav` (SPA/beacon client navigation).
    pub kind: &'static str,
    /// Curated bot label, empty for a human visitor.
    pub bot_label: &'static str,
    /// Curated bot group, empty (`""`) for a human visitor.
    pub bot_group: &'static str,
    /// External referrer host without `www.`, or empty for direct/same-host.
    pub referrer: String,
    /// Uppercase 2-letter country code, or empty when unknown.
    pub country: String,
    /// `desktop` | `mobile` | `tablet` | `unknown` | `bot`.
    pub device: &'static str,
    /// Browser label (Void's curated names, `Bot`, or `Other`).
    pub browser: &'static str,
    /// Raw User-Agent truncated to [`MAX_VISIT_UA_BYTES`], or empty.
    pub user_agent: String,
}

impl VisitView {
    /// The traffic class stored in `traffic`: bots carry a non-empty group.
    pub fn traffic(&self) -> &'static str {
        if self.bot_group.is_empty() {
            "human"
        } else {
            "bot"
        }
    }
}

/// One parsed User-Agent, mirroring `parseUserAgent` in Void's
/// `@void/edge/visit-analytics`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedUserAgent {
    pub device: &'static str,
    pub browser: &'static str,
    pub bot_label: &'static str,
    pub group: &'static str,
}

const BOT_TOKENS: &[(&str, &str, &str)] = &[
    // AI crawlers, AI search and AI assistants fetching on a user's behalf.
    ("gptbot", "GPTBot", "ai"),
    ("chatgpt-user", "ChatGPT-User", "ai"),
    ("oai-searchbot", "OAI-SearchBot", "ai"),
    ("claudebot", "ClaudeBot", "ai"),
    ("claude-user", "Claude-User", "ai"),
    ("claude-searchbot", "Claude-SearchBot", "ai"),
    ("claude-web", "Claude-Web", "ai"),
    ("anthropic-ai", "anthropic-ai", "ai"),
    ("perplexitybot", "PerplexityBot", "ai"),
    ("perplexity-user", "Perplexity-User", "ai"),
    ("meta-externalagent", "Meta-ExternalAgent", "ai"),
    ("meta-externalfetcher", "Meta-ExternalFetcher", "ai"),
    ("facebookbot", "FacebookBot", "ai"),
    ("bytespider", "Bytespider", "ai"),
    ("ccbot", "CCBot", "ai"),
    ("amazonbot", "Amazonbot", "ai"),
    ("duckassistbot", "DuckAssistBot", "ai"),
    ("google-cloudvertexbot", "Google-CloudVertexBot", "ai"),
    ("mistralai-user", "MistralAI-User", "ai"),
    ("cohere-ai", "cohere-ai", "ai"),
    ("cohere-training-data-crawler", "cohere-ai", "ai"),
    ("applebot-extended", "Applebot-Extended", "ai"),
    ("youbot", "YouBot", "ai"),
    ("ai2bot", "AI2Bot", "ai"),
    ("diffbot", "Diffbot", "ai"),
    ("timpibot", "Timpibot", "ai"),
    ("imagesiftbot", "ImagesiftBot", "ai"),
    // Search engines.
    ("googlebot", "Googlebot", "search"),
    ("adsbot-google", "Googlebot", "search"),
    ("mediapartners-google", "Googlebot", "search"),
    ("storebot-google", "Googlebot", "search"),
    ("google-inspectiontool", "Googlebot", "search"),
    ("googleother", "Googlebot", "search"),
    ("bingbot", "Bingbot", "search"),
    ("bingpreview", "Bingbot", "search"),
    ("adidxbot", "Bingbot", "search"),
    ("applebot", "Applebot", "search"),
    ("duckduckbot", "DuckDuckBot", "search"),
    ("duckduckgo-favicons-bot", "DuckDuckBot", "search"),
    ("yandexbot", "YandexBot", "search"),
    ("yandex.com/bots", "YandexBot", "search"),
    ("baiduspider", "Baiduspider", "search"),
    ("yahoo! slurp", "Yahoo Slurp", "search"),
    ("sogou web spider", "Sogou", "search"),
    ("seznambot", "SeznamBot", "search"),
    ("petalbot", "PetalBot", "search"),
    ("qwantbot", "Qwantbot", "search"),
    ("mojeekbot", "MojeekBot", "search"),
    // Web archives.
    ("archive.org_bot", "archive.org_bot", "other"),
    // Link previews in social and chat apps.
    ("facebookexternalhit", "Facebook", "social"),
    ("facebookcatalog", "Facebook", "social"),
    ("twitterbot", "Twitterbot", "social"),
    ("linkedinbot", "LinkedInBot", "social"),
    ("slackbot", "Slackbot", "social"),
    ("slack-imgproxy", "Slackbot", "social"),
    ("discordbot", "Discordbot", "social"),
    ("telegrambot", "TelegramBot", "social"),
    ("whatsapp/", "WhatsApp", "social"),
    ("pinterestbot", "Pinterestbot", "social"),
    ("redditbot", "Redditbot", "social"),
    ("skypeuripreview", "Skype", "social"),
    ("embedly", "Embedly", "social"),
    ("mastodon/", "Mastodon", "social"),
    ("cardyb", "Bluesky", "social"),
    // SEO crawlers and site auditors.
    ("ahrefsbot", "AhrefsBot", "seo"),
    ("ahrefssiteaudit", "AhrefsBot", "seo"),
    ("semrushbot", "SemrushBot", "seo"),
    ("siteauditbot", "SemrushBot", "seo"),
    ("mj12bot", "MJ12bot", "seo"),
    ("dotbot", "DotBot", "seo"),
    ("rogerbot", "Rogerbot", "seo"),
    ("blexbot", "BLEXBot", "seo"),
    ("serpstatbot", "SerpStatBot", "seo"),
    ("dataforseobot", "DataForSeoBot", "seo"),
    ("barkrowler", "Barkrowler", "seo"),
    ("screaming frog", "Screaming Frog", "seo"),
    // Uptime and synthetic monitors; dropped before writing a view.
    ("uptimerobot", "UptimeRobot", "monitor"),
    ("pingdom", "Pingdom", "monitor"),
    ("statuscake", "StatusCake", "monitor"),
    ("checkly", "Checkly", "monitor"),
    ("site24x7", "Site24x7", "monitor"),
    ("better uptime", "Better Stack", "monitor"),
    ("betteruptime", "Better Stack", "monitor"),
    ("uptime-kuma", "Uptime Kuma", "monitor"),
    ("datadogsynthetics", "Datadog", "monitor"),
    ("newrelicpinger", "New Relic", "monitor"),
    ("freshping", "Freshping", "monitor"),
    ("hetrixtools", "HetrixTools", "monitor"),
    ("updown.io", "updown.io", "monitor"),
    (
        "cloudflare-healthchecks",
        "Cloudflare Health Checks",
        "monitor",
    ),
    // HTTP libraries, command-line clients and headless browsers.
    ("curl/", "curl", "tool"),
    ("wget/", "Wget", "tool"),
    ("python-requests", "python-requests", "tool"),
    ("python-urllib", "Python urllib", "tool"),
    ("python-httpx", "HTTPX", "tool"),
    ("aiohttp", "aiohttp", "tool"),
    ("scrapy", "Scrapy", "tool"),
    ("go-http-client", "Go-http-client", "tool"),
    ("okhttp", "OkHttp", "tool"),
    ("axios/", "axios", "tool"),
    ("node-fetch", "node-fetch", "tool"),
    ("undici", "undici", "tool"),
    ("bun/", "Bun", "tool"),
    ("deno/", "Deno", "tool"),
    ("java/", "Java", "tool"),
    ("apache-httpclient", "Java", "tool"),
    ("libwww-perl", "libwww-perl", "tool"),
    ("postmanruntime", "Postman", "tool"),
    ("insomnia", "Insomnia", "tool"),
    ("httpie", "HTTPie", "tool"),
    ("headlesschrome", "HeadlessChrome", "tool"),
    ("chrome-lighthouse", "Lighthouse", "tool"),
    ("phantomjs", "PhantomJS", "tool"),
];

const CRUBOT_EXCEPTION: &str = "cu";
const GENERIC_BOT_WORDS: &[&str] = &["bot", "crawl", "spider", "scraper", "fetcher"];
const OTHER_BOT_LABEL: &str = "Other bot";

const TABLET_TOKENS: &[&str] = &["ipad", "tablet", "kindle", "silk/", "playbook"];
const MOBILE_TOKENS: &[&str] = &[
    "mobile",
    "iphone",
    "ipod",
    "android",
    "windows phone",
    "blackberry",
    "opera mini",
];
const DESKTOP_TOKENS: &[&str] = &["windows", "macintosh", "mac os x", "x11", "linux", "cros "];

const BROWSER_TOKENS: &[(&str, &str)] = &[
    ("edg/", "Edge"),
    ("edga/", "Edge"),
    ("edgios/", "Edge"),
    ("edge/", "Edge"),
    ("opr/", "Opera"),
    ("opios/", "Opera"),
    ("opera", "Opera"),
    ("samsungbrowser/", "Samsung Internet"),
    ("yabrowser/", "Yandex"),
    ("ucbrowser/", "UC Browser"),
    ("vivaldi/", "Vivaldi"),
    ("duckduckgo/", "DuckDuckGo"),
    ("ddg/", "DuckDuckGo"),
    ("fban/", "In-app"),
    ("fbav/", "In-app"),
    ("instagram", "In-app"),
    ("micromessenger/", "In-app"),
    ("line/", "In-app"),
    ("bytedancewebview", "In-app"),
    ("musical_ly", "In-app"),
    ("snapchat", "In-app"),
    ("; wv)", "In-app"),
    ("firefox/", "Firefox"),
    ("fxios/", "Firefox"),
    ("crios/", "Chrome"),
    ("chrome/", "Chrome"),
    ("chromium/", "Chrome"),
    ("safari/", "Safari"),
];

fn has_generic_bot_word(lower: &str) -> bool {
    for word in GENERIC_BOT_WORDS {
        let mut from = 0usize;
        while let Some(rel) = lower[from..].find(word) {
            let index = from + rel;
            let is_cubot =
                *word == "bot" && index >= 2 && &lower[index - 2..index] == CRUBOT_EXCEPTION;
            if !is_cubot {
                return true;
            }
            from = index + word.len();
        }
    }
    false
}

fn match_bot(lower: &str) -> Option<(&'static str, &'static str)> {
    if lower == "node" {
        return Some(("Node.js", "tool"));
    }
    for (token, label, group) in BOT_TOKENS {
        if lower.contains(token) {
            return Some((label, group));
        }
    }
    if has_generic_bot_word(lower) || lower.contains("+http") {
        return Some((OTHER_BOT_LABEL, "other"));
    }
    None
}

fn match_device(lower: &str, sec_ch_ua_mobile: Option<&str>) -> &'static str {
    if sec_ch_ua_mobile.is_some_and(|value| value.trim() == "?1") {
        return "mobile";
    }
    if TABLET_TOKENS.iter().any(|token| lower.contains(token))
        || (lower.contains("android") && !lower.contains("mobile"))
    {
        return "tablet";
    }
    if MOBILE_TOKENS.iter().any(|token| lower.contains(token)) {
        return "mobile";
    }
    if DESKTOP_TOKENS.iter().any(|token| lower.contains(token)) {
        return "desktop";
    }
    "unknown"
}

fn match_browser(lower: &str, sec_ch_ua: Option<&str>) -> &'static str {
    for (token, label) in BROWSER_TOKENS {
        if lower.contains(token) {
            if *label == "Chrome"
                && sec_ch_ua.is_some_and(|ua| ua.to_ascii_lowercase().contains("\"brave\""))
            {
                return "Brave";
            }
            return label;
        }
    }
    "Other"
}

/// Classify one User-Agent the way Void's visit analytics does. An empty UA
/// is a bot (`No user agent`, group `tool`).
pub fn parse_user_agent(
    ua: Option<&str>,
    sec_ch_ua_mobile: Option<&str>,
    sec_ch_ua: Option<&str>,
) -> ParsedUserAgent {
    let original = ua.unwrap_or("").trim();
    if original.is_empty() {
        return ParsedUserAgent {
            device: "bot",
            browser: "Bot",
            bot_label: "No user agent",
            group: "tool",
        };
    }
    let lower = original.to_ascii_lowercase();
    if let Some((bot_label, group)) = match_bot(&lower) {
        return ParsedUserAgent {
            device: "bot",
            browser: "Bot",
            bot_label,
            group,
        };
    }
    ParsedUserAgent {
        device: match_device(&lower, sec_ch_ua_mobile),
        browser: match_browser(&lower, sec_ch_ua),
        bot_label: "",
        group: "",
    }
}

/// Truncate to `max` bytes at a character boundary.
fn truncate_bytes(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text;
    out.truncate(end);
    out
}

/// Normalize a request host: lowercase, no port, no trailing dot.
pub fn normalize_visit_host(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(host) = crate::edge::edge::normalize_edge_host(trimmed) {
        return truncate_bytes(host, MAX_VISIT_HOST_BYTES);
    }
    let lower = trimmed.to_ascii_lowercase();
    let bare = if lower.starts_with('[') {
        lower
            .split_once(']')
            .map(|(inner, _)| format!("{inner}]"))
            .unwrap_or_else(|| lower.clone())
    } else {
        lower
            .split_once(':')
            .map(|(h, _)| h.to_string())
            .unwrap_or_else(|| lower.clone())
    };
    let bare = bare.trim_end_matches('.');
    truncate_bytes(bare.to_string(), MAX_VISIT_HOST_BYTES)
}

fn without_www(host: &str) -> &str {
    host.strip_prefix("www.").unwrap_or(host)
}

/// External referrer host without `www.`, or `""` for direct/same-host and
/// non-http(s) referrers — matching Void's `referrerHost`.
pub fn visit_referrer_of(referer: Option<&str>, host: &str) -> String {
    let Some(raw) = referer.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let Some((scheme, rest)) = raw.split_once("://") else {
        return String::new();
    };
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "android-app") {
        return String::new();
    }
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(rest.split(['/', '?', '#']).next().unwrap_or_default());
    let host_part = if authority.starts_with('[') {
        authority
            .split_once(']')
            .map(|(inner, _)| {
                let inner = inner.strip_prefix('[').unwrap_or(inner);
                format!("[{inner}]")
            })
            .unwrap_or_else(|| authority.to_string())
    } else {
        authority
            .split_once(':')
            .map(|(h, _)| h.to_string())
            .unwrap_or_else(|| authority.to_string())
    };
    let host_part = host_part.trim_end_matches('.').to_ascii_lowercase();
    let domain = without_www(&host_part);
    if domain.is_empty() || domain == without_www(&host.to_ascii_lowercase()) {
        return String::new();
    }
    truncate_bytes(domain.to_string(), MAX_VISIT_HOST_BYTES)
}

/// Uppercase 2-letter country code, or `""` for missing/unknown.
pub fn visit_country_of(header: Option<&str>) -> String {
    let Some(raw) = header else {
        return String::new();
    };
    let upper = raw.trim().to_ascii_uppercase();
    if upper.len() == 2
        && upper.bytes().all(|b| b.is_ascii_alphabetic())
        && upper != "XX"
        && upper != "T1"
    {
        upper
    } else {
        String::new()
    }
}

/// The request inputs one access-log line carries for visit classification.
pub struct VisitRequest<'a> {
    pub method: &'a str,
    /// Query-less path (the access-log parser already strips `?`).
    pub path: &'a str,
    pub host: &'a str,
    pub status: i64,
    pub sec_fetch_dest: Option<&'a str>,
    pub sec_fetch_mode: Option<&'a str>,
    pub purpose: Option<&'a str>,
    pub sec_purpose: Option<&'a str>,
    pub x_moz: Option<&'a str>,
    pub x_purpose: Option<&'a str>,
    pub accept: Option<&'a str>,
    pub referer: Option<&'a str>,
    pub user_agent: Option<&'a str>,
    /// Response `Content-Type` from the Caddy access log (`resp_headers`):
    /// Void counts only HTML responses (plus 304 with an HTML `Accept`).
    pub content_type: Option<&'a str>,
    pub country: Option<&'a str>,
    pub sec_ch_ua_mobile: Option<&'a str>,
    pub sec_ch_ua: Option<&'a str>,
}

fn is_prefetch(req: &VisitRequest<'_>) -> bool {
    let eq = |v: Option<&str>, want: &str| v.is_some_and(|x| x.trim().eq_ignore_ascii_case(want));
    eq(req.purpose, "prefetch")
        || eq(req.x_moz, "prefetch")
        || eq(req.x_purpose, "preview")
        || req
            .sec_purpose
            .is_some_and(|v| v.trim().to_ascii_lowercase().starts_with("prefetch"))
}

fn is_counted_status(status: i64) -> bool {
    status == 304 || ((200..300).contains(&status) && status != 204 && status != 206)
}

/// Whether a response `Content-Type` names HTML (its media type only),
/// matching Void's `isHtmlResponse`: `text/html; charset=utf-8` counts,
/// `application/pdf` / `application/json` do not.
fn is_html_content_type(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|value| {
        value
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("text/html")
    })
}

/// Classify one access-log request as a Void page view: a successful GET
/// document navigation (or 304) from a non-monitor client, excluding
/// prefetches and the edge health path.
pub fn classify_visit(req: &VisitRequest<'_>) -> Option<VisitView> {
    if req.method != "GET" || !is_counted_status(req.status) {
        return None;
    }
    if is_prefetch(req) {
        return None;
    }
    if req.path == "/.well-known/cello/health" {
        return None;
    }
    let dest = req.sec_fetch_dest.map(str::trim).filter(|v| !v.is_empty());
    let mode = req.sec_fetch_mode.map(str::trim).filter(|v| !v.is_empty());
    if dest.is_some_and(|v| !v.eq_ignore_ascii_case("document")) {
        return None;
    }
    if mode.is_some_and(|v| !v.eq_ignore_ascii_case("navigate")) {
        return None;
    }
    // Void's isDocumentRequest: an HTML response, or a 304 whose request
    // accepts HTML (a browser revalidation). Downloads (PDF/JSON/files) are
    // not document views even with `Accept: text/html`.
    let accept_html = req
        .accept
        .is_some_and(|v| v.to_ascii_lowercase().contains("text/html"));
    let document = is_html_content_type(req.content_type) || (req.status == 304 && accept_html);
    if !document {
        return None;
    }
    let parsed = parse_user_agent(req.user_agent, req.sec_ch_ua_mobile, req.sec_ch_ua);
    if parsed.group == "monitor" {
        return None;
    }
    let host = normalize_visit_host(req.host);
    if host.is_empty() {
        return None;
    }
    let path = if req.path.is_empty() { "/" } else { req.path };
    Some(VisitView {
        host,
        path: truncate_bytes(path.to_string(), MAX_VISIT_PATH_BYTES),
        kind: "document",
        bot_label: parsed.bot_label,
        bot_group: parsed.group,
        referrer: visit_referrer_of(req.referer, &normalize_visit_host(req.host)),
        country: visit_country_of(req.country),
        device: parsed.device,
        browser: parsed.browser,
        user_agent: truncate_bytes(req.user_agent.unwrap_or("").to_string(), MAX_VISIT_UA_BYTES),
    })
}

/// Build a client-navigation (`nav`) view from the browser beacon. The
/// beacon intake has already proved same-host origin and dropped bots.
/// `sec_ch_ua_mobile`/`sec_ch_ua` are the forwarded client hints.
pub fn nav_visit(
    host: &str,
    path: &str,
    referrer: &str,
    user_agent: &str,
    country: Option<&str>,
    sec_ch_ua_mobile: Option<&str>,
    sec_ch_ua: Option<&str>,
) -> VisitView {
    let host = normalize_visit_host(host);
    let parsed = parse_user_agent(Some(user_agent), sec_ch_ua_mobile, sec_ch_ua);
    VisitView {
        referrer: visit_referrer_of(
            if referrer.is_empty() {
                None
            } else {
                Some(referrer)
            },
            &host,
        ),
        country: visit_country_of(country),
        host,
        path: truncate_bytes(path.to_string(), MAX_VISIT_PATH_BYTES),
        kind: "nav",
        bot_label: parsed.bot_label,
        bot_group: parsed.group,
        device: parsed.device,
        browser: parsed.browser,
        user_agent: truncate_bytes(user_agent.to_string(), MAX_VISIT_UA_BYTES),
    }
}

/// Whether a project's analytics/telemetry switch is on (absent row = ON).
/// Read inside the caller's connection/transaction so the check shares the
/// line's snapshot.
pub async fn analytics_enabled(conn: &mut SqliteConnection, app_id: &str) -> sqlx::Result<bool> {
    let row: Option<(i64,)> =
        sqlx::query_as("SELECT enabled FROM project_browser_telemetry WHERE app_id = ?")
            .bind(app_id)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(row.is_none_or(|(enabled,)| enabled != 0))
}

/// Fold one access-log view into `traffic_visit_hour` inside the caller's
/// transaction. Applies the hour's per-dimension key caps (via
/// `traffic_visit_key`) and per-hour cell cap before upserting, so the
/// table's cardinality is bounded no matter what a visitor sends.
pub async fn record_visit(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    bucket_hour: &str,
    day: i64,
    view: &VisitView,
) -> sqlx::Result<()> {
    record_visit_with(conn, app_id, environment_id, bucket_hour, day, view, true).await
}

/// Record a beacon-sourced `nav` view only when `view.path` was already
/// served as a document view for the app that UTC day, and without
/// registering new `host`/`referrer`/`user_agent` dimension keys (unknown
/// values fold into `(other)`). Returns whether the view was recorded.
pub async fn record_beacon_nav(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    bucket_hour: &str,
    day: i64,
    view: &VisitView,
) -> sqlx::Result<bool> {
    let served_as_document: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM metrics.traffic_visit_hour \
         WHERE app_id = ? AND environment_id = ? AND day = ? AND path = ? \
           AND kind = 'document')",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(day)
    .bind(&view.path)
    .fetch_one(&mut *conn)
    .await?;
    if served_as_document == 0 {
        return Ok(false);
    }
    record_visit_with(conn, app_id, environment_id, bucket_hour, day, view, false).await?;
    Ok(true)
}

async fn record_visit_with(
    conn: &mut SqliteConnection,
    app_id: &str,
    environment_id: &str,
    bucket_hour: &str,
    day: i64,
    view: &VisitView,
    allow_new_keys: bool,
) -> sqlx::Result<()> {
    // 1. Bound the four unbounded string dimensions per (app, env, hour).
    let candidates: [(&str, &str); 4] = [
        ("host", view.host.as_str()),
        ("path", view.path.as_str()),
        ("referrer", view.referrer.as_str()),
        ("user_agent", view.user_agent.as_str()),
    ];
    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new("WITH incoming(idx, dim, key) AS (");
    qb.push_values(candidates.iter().enumerate(), |mut b, (idx, (dim, key))| {
        b.push_bind(idx as i64).push_bind(*dim).push_bind(*key);
    });
    qb.push(") SELECT EXISTS(SELECT 1 FROM metrics.traffic_visit_key t WHERE t.app_id = ")
        .push_bind(app_id)
        .push(" AND t.environment_id = ")
        .push_bind(environment_id)
        .push(" AND t.bucket_hour = ")
        .push_bind(bucket_hour)
        .push(" AND t.dim = i.dim AND t.key = i.key), (SELECT COUNT(*) FROM metrics.traffic_visit_key t WHERE t.app_id = ")
        .push_bind(app_id)
        .push(" AND t.environment_id = ")
        .push_bind(environment_id)
        .push(" AND t.bucket_hour = ")
        .push_bind(bucket_hour)
        .push(" AND t.dim = i.dim) FROM incoming i ORDER BY i.idx");
    let found: Vec<(i64, i64)> = qb.build_query_as().fetch_all(&mut *conn).await?;
    let mut keys: Vec<String> = Vec::with_capacity(4);
    let mut new_keys: Vec<(&str, &str)> = Vec::new();
    for (idx, (exists, count)) in found.into_iter().enumerate() {
        let (dim, key) = candidates[idx];
        if exists != 0 {
            keys.push(key.to_string());
        } else if allow_new_keys && count < MAX_VISIT_KEYS_PER_DIM {
            keys.push(key.to_string());
            if key != OTHER_KEY {
                new_keys.push((dim, key));
            }
        } else if !allow_new_keys && dim == "path" {
            // The beacon path was already validated against this day's
            // document views; keep it without spending the hourly key budget.
            keys.push(key.to_string());
        } else {
            keys.push(OTHER_KEY.to_string());
        }
    }
    if !new_keys.is_empty() {
        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "INSERT OR IGNORE INTO metrics.traffic_visit_key \
             (app_id, environment_id, bucket_hour, dim, key) ",
        );
        qb.push_values(new_keys.iter(), |mut b, (dim, key)| {
            b.push_bind(app_id)
                .push_bind(environment_id)
                .push_bind(bucket_hour)
                .push_bind(*dim)
                .push_bind(*key);
        });
        qb.build().execute(&mut *conn).await?;
    }
    let host = &keys[0];
    let path = &keys[1];
    let referrer = &keys[2];
    let user_agent = &keys[3];
    let traffic = view.traffic();
    let (mut bot_label, mut bot_group, mut country, mut device, mut browser) = (
        view.bot_label.to_string(),
        view.bot_group.to_string(),
        view.country.clone(),
        view.device.to_string(),
        view.browser.to_string(),
    );

    // 2. Bound the total cells per hour: a new cell past the cap folds into a
    //    coarse `(other)` row for that hour (keeping kind and traffic so
    //    totals and the human/bot split stay exact).
    let row_exists: i64 = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM metrics.traffic_visit_hour \
         WHERE app_id = ? AND environment_id = ? AND bucket_hour = ? AND host = ? \
           AND path = ? AND kind = ? AND traffic = ? AND bot_label = ? \
           AND bot_group = ? AND referrer = ? AND country = ? AND device = ? \
           AND browser = ? AND user_agent = ?)",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(bucket_hour)
    .bind(host)
    .bind(path)
    .bind(view.kind)
    .bind(traffic)
    .bind(&bot_label)
    .bind(&bot_group)
    .bind(referrer)
    .bind(&country)
    .bind(&device)
    .bind(&browser)
    .bind(user_agent)
    .fetch_one(&mut *conn)
    .await?;
    let (mut host, mut path, mut referrer, mut user_agent) = (
        host.as_str(),
        path.as_str(),
        referrer.as_str(),
        user_agent.as_str(),
    );
    if row_exists == 0 {
        let hour_cells: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM metrics.traffic_visit_hour \
             WHERE app_id = ? AND environment_id = ? AND bucket_hour = ?",
        )
        .bind(app_id)
        .bind(environment_id)
        .bind(bucket_hour)
        .fetch_one(&mut *conn)
        .await?;
        if hour_cells >= MAX_VISIT_CELLS_PER_HOUR {
            host = OTHER_KEY;
            path = OTHER_KEY;
            referrer = OTHER_KEY;
            user_agent = OTHER_KEY;
            country = OTHER_KEY.to_string();
            device = OTHER_KEY.to_string();
            browser = OTHER_KEY.to_string();
            if !bot_group.is_empty() {
                bot_label = "Other bot".to_string();
                bot_group = "other".to_string();
            }
        }
    }

    sqlx::query(
        "INSERT INTO metrics.traffic_visit_hour \
         (app_id, environment_id, day, bucket_hour, host, path, kind, traffic, \
          bot_label, bot_group, referrer, country, device, browser, user_agent, views) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1) \
         ON CONFLICT(app_id, environment_id, bucket_hour, host, path, kind, traffic, \
                     bot_label, bot_group, referrer, country, device, browser, user_agent) \
         DO UPDATE SET views = views + 1",
    )
    .bind(app_id)
    .bind(environment_id)
    .bind(day)
    .bind(bucket_hour)
    .bind(host)
    .bind(path)
    .bind(view.kind)
    .bind(traffic)
    .bind(&bot_label)
    .bind(&bot_group)
    .bind(referrer)
    .bind(&country)
    .bind(&device)
    .bind(&browser)
    .bind(user_agent)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// One grouped total-series row (human+bot by report bucket, kind, traffic).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct VisitSeriesRow {
    pub bucket: i64,
    pub kind: String,
    pub traffic: String,
    pub views: i64,
}

/// One grouped bot-label series row (bot views by report bucket and label).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct VisitBotSeriesRow {
    pub bucket: i64,
    pub bot_label: String,
    pub bot_group: String,
    pub views: i64,
}

/// Hard bounds on `load_series` output rows: totals are at most
/// 90 buckets * 2 kinds * 2 traffic classes = 360 (< 512); bot labels are the
/// curated parser set (~100) per bucket, well under 16 384.
pub const MAX_SERIES_TOTAL_ROWS: i64 = 512;
pub const MAX_SERIES_BOT_ROWS: i64 = 16_384;

/// Exact host/path filters shared by the visit reads; `traffic` is
/// `Some("human")`/`Some("bot")` or `None` for all (series ignores it).
#[derive(Debug, Clone, Copy, Default)]
pub struct VisitFilter<'a> {
    pub host: Option<&'a str>,
    pub path: Option<&'a str>,
    pub traffic: Option<&'a str>,
}

fn series_filter(qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>, filters: &VisitFilter<'_>) {
    if let Some(host) = filters.host {
        qb.push(" AND host = ").push_bind(host.to_string());
    }
    if let Some(path) = filters.path {
        qb.push(" AND path = ").push_bind(path.to_string());
    }
}

fn traffic_filter(qb: &mut sqlx::QueryBuilder<sqlx::Sqlite>, filters: &VisitFilter<'_>) {
    if let Some(traffic) = filters.traffic {
        qb.push(" AND traffic = ").push_bind(traffic.to_string());
    }
}

/// Production page-view series rows aggregated directly into report buckets
/// (`bucket_seconds`, returned as the bucket's epoch-second start): totals by
/// `(bucket, kind, traffic)` plus bot-label rows by `(bucket, label, group)`.
/// Both queries have hard output bounds ([`MAX_SERIES_TOTAL_ROWS`], and
/// [`MAX_SERIES_BOT_ROWS`] ordered by views descending so a future label table
/// growth cannot unboundedly scan into memory).
pub async fn load_series(
    pool: &SqlitePool,
    app_id: &str,
    since_hour: &str,
    bucket_seconds: i64,
    filters: &VisitFilter<'_>,
) -> sqlx::Result<(Vec<VisitSeriesRow>, Vec<VisitBotSeriesRow>)> {
    let mut totals = sqlx::QueryBuilder::<sqlx::Sqlite>::new("SELECT (unixepoch(bucket_hour) / ");
    totals
        .push_bind(bucket_seconds)
        .push(") * ")
        .push_bind(bucket_seconds)
        .push(
            " AS bucket, kind, traffic, SUM(views) AS views \
               FROM metrics.traffic_visit_hour WHERE app_id = ",
        )
        .push_bind(app_id.to_string())
        .push(" AND environment_id = '' AND bucket_hour >= ")
        .push_bind(since_hour.to_string());
    series_filter(&mut totals, filters);
    totals
        .push(
            " GROUP BY bucket, kind, traffic \
             ORDER BY bucket, kind, traffic LIMIT ",
        )
        .push_bind(MAX_SERIES_TOTAL_ROWS);
    let totals = totals
        .build_query_as::<VisitSeriesRow>()
        .fetch_all(pool)
        .await?;

    let mut bots = sqlx::QueryBuilder::<sqlx::Sqlite>::new("SELECT (unixepoch(bucket_hour) / ");
    bots.push_bind(bucket_seconds)
        .push(") * ")
        .push_bind(bucket_seconds)
        .push(
            " AS bucket, bot_label, bot_group, SUM(views) AS views \
               FROM metrics.traffic_visit_hour WHERE app_id = ",
        )
        .push_bind(app_id.to_string())
        .push(" AND environment_id = '' AND bucket_hour >= ")
        .push_bind(since_hour.to_string());
    series_filter(&mut bots, filters);
    bots.push(
        " AND traffic = 'bot' GROUP BY bucket, bot_label, bot_group \
               ORDER BY SUM(views) DESC, bucket, bot_label, bot_group LIMIT ",
    )
    .push_bind(MAX_SERIES_BOT_ROWS);
    let bot_rows = bots
        .build_query_as::<VisitBotSeriesRow>()
        .fetch_all(pool)
        .await?;
    Ok((totals, bot_rows))
}

/// A fixed top-list dimension of the visit report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisitTopList {
    Page,
    Referrer,
    Country,
    Device,
    Browser,
}

impl VisitTopList {
    fn column(self) -> &'static str {
        match self {
            Self::Page => "path",
            Self::Referrer => "referrer",
            Self::Country => "country",
            Self::Device => "device",
            Self::Browser => "browser",
        }
    }
}

/// Top values of one report dimension, most viewed first, bounded to `limit`.
pub async fn load_top(
    pool: &SqlitePool,
    app_id: &str,
    since_hour: &str,
    filters: &VisitFilter<'_>,
    list: VisitTopList,
    limit: i64,
) -> sqlx::Result<Vec<(String, i64)>> {
    let column = list.column();
    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new("SELECT ");
    qb.push(column)
        .push(", SUM(views) AS views FROM metrics.traffic_visit_hour WHERE app_id = ")
        .push_bind(app_id.to_string())
        .push(" AND environment_id = '' AND bucket_hour >= ")
        .push_bind(since_hour.to_string());
    series_filter(&mut qb, filters);
    traffic_filter(&mut qb, filters);
    qb.push(" GROUP BY ")
        .push(column)
        .push(" ORDER BY SUM(views) DESC, ")
        .push(column)
        .push(" ASC LIMIT ")
        .push_bind(limit);
    qb.build_query_as::<(String, i64)>().fetch_all(pool).await
}

/// A `--by` grouping column of the breakdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisitBreakdownColumn {
    Path,
    UserAgent,
}

impl VisitBreakdownColumn {
    pub fn id(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::UserAgent => "userAgent",
        }
    }
    fn column(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::UserAgent => "user_agent",
        }
    }
}

/// One breakdown row; only the grouped columns are populated.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct VisitBreakdownRow {
    #[sqlx(default)]
    pub path: Option<String>,
    #[sqlx(default)]
    pub user_agent: Option<String>,
    pub views: i64,
}

/// Views grouped by path, user agent, or both, most viewed first (ties by
/// path then user agent ascending), bounded to `limit`.
pub async fn load_breakdown(
    pool: &SqlitePool,
    app_id: &str,
    since_hour: &str,
    filters: &VisitFilter<'_>,
    by: &[VisitBreakdownColumn],
    limit: i64,
) -> sqlx::Result<Vec<VisitBreakdownRow>> {
    let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new("SELECT ");
    let mut select = Vec::with_capacity(3);
    if by.contains(&VisitBreakdownColumn::Path) {
        select.push("path");
    }
    if by.contains(&VisitBreakdownColumn::UserAgent) {
        select.push("user_agent");
    }
    select.push("SUM(views) AS views");
    qb.push(select.join(", "))
        .push(" FROM metrics.traffic_visit_hour WHERE app_id = ")
        .push_bind(app_id.to_string())
        .push(" AND environment_id = '' AND bucket_hour >= ")
        .push_bind(since_hour.to_string());
    series_filter(&mut qb, filters);
    traffic_filter(&mut qb, filters);
    let mut group: Vec<&str> = Vec::with_capacity(2);
    let mut order: Vec<&str> = Vec::with_capacity(2);
    if by.contains(&VisitBreakdownColumn::Path) {
        group.push(VisitBreakdownColumn::Path.column());
        order.push("path ASC");
    }
    if by.contains(&VisitBreakdownColumn::UserAgent) {
        group.push(VisitBreakdownColumn::UserAgent.column());
        order.push("user_agent ASC");
    }
    if group.is_empty() {
        return Ok(Vec::new());
    }
    qb.push(" GROUP BY ")
        .push(group.join(", "))
        .push(" ORDER BY SUM(views) DESC, ")
        .push(order.join(", "))
        .push(" LIMIT ")
        .push_bind(limit);
    qb.build_query_as::<VisitBreakdownRow>()
        .fetch_all(pool)
        .await
}

/// The UTC hour stamp used by the hourly visit buckets.
pub fn hour_stamp(secs: i64) -> String {
    DateTime::<Utc>::from_timestamp(secs, 0)
        .map(|d| d.format("%Y-%m-%dT%H:00:00Z").to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::metrics::tests::FileDb;

    fn request<'a>(ua: &'a str, path: &'a str) -> VisitRequest<'a> {
        VisitRequest {
            method: "GET",
            path,
            host: "blog.example.com:8443",
            status: 200,
            sec_fetch_dest: Some("document"),
            sec_fetch_mode: Some("navigate"),
            purpose: None,
            sec_purpose: None,
            x_moz: None,
            x_purpose: None,
            accept: Some("text/html"),
            referer: Some("https://www.google.com/search?q=secret"),
            user_agent: Some(ua),
            content_type: Some("text/html; charset=utf-8"),
            country: Some("de"),
            sec_ch_ua_mobile: None,
            sec_ch_ua: None,
        }
    }

    #[test]
    fn parser_matches_void_labels() {
        let chrome = parse_user_agent(
            Some("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0 Safari/537.36"),
            None,
            None,
        );
        assert_eq!(
            chrome,
            ParsedUserAgent {
                device: "desktop",
                browser: "Chrome",
                bot_label: "",
                group: "",
            }
        );
        let gpt = parse_user_agent(
            Some("Mozilla/5.0 AppleWebKit/537.36 GPTBot/1.2"),
            None,
            None,
        );
        assert_eq!(
            (gpt.device, gpt.browser, gpt.bot_label, gpt.group),
            ("bot", "Bot", "GPTBot", "ai")
        );
        let monitor = parse_user_agent(Some("Pingdom.com_bot_version_1.4"), None, None);
        assert_eq!(monitor.group, "monitor");
        let none = parse_user_agent(None, None, None);
        assert_eq!((none.bot_label, none.group), ("No user agent", "tool"));
        // `bot` inside CUBOT is a phone brand, not a crawler.
        let cubot = parse_user_agent(
            Some("Mozilla/5.0 (Linux; Android 11; CUBOT_X30) Chrome/131.0 Mobile Safari/537.36"),
            None,
            None,
        );
        assert_eq!(cubot.group, "");
        assert_eq!(cubot.device, "mobile");
        let brave = parse_user_agent(
            Some("Mozilla/5.0 Chrome/131.0 Safari/537.36"),
            None,
            Some("\"Brave\";v=\"131\""),
        );
        assert_eq!(brave.browser, "Brave");
    }

    #[test]
    fn classifier_gates_views_like_void() {
        let view = classify_visit(&request(
            "Mozilla/5.0 Chrome/131.0 Safari/537.36",
            "/post?x=1",
        ))
        .expect("view");
        assert_eq!(view.host, "blog.example.com");
        assert_eq!(view.path, "/post?x=1");
        assert_eq!(view.referrer, "google.com");
        assert_eq!(view.country, "DE");
        assert_eq!(view.traffic(), "human");

        let mut prefetch = request("Mozilla/5.0 Chrome/131.0", "/post");
        prefetch.sec_purpose = Some("prefetch;prerender");
        assert!(classify_visit(&prefetch).is_none());

        let mut asset = request("Mozilla/5.0 Chrome/131.0", "/app.js");
        asset.sec_fetch_dest = Some("script");
        assert!(classify_visit(&asset).is_none());

        let mut head = request("Mozilla/5.0 Chrome/131.0", "/post");
        head.method = "HEAD";
        assert!(classify_visit(&head).is_none());

        let mut error = request("Mozilla/5.0 Chrome/131.0", "/post");
        error.status = 500;
        assert!(classify_visit(&error).is_none());

        let mut revalidate = request("Mozilla/5.0 Chrome/131.0", "/post");
        revalidate.status = 304;
        revalidate.sec_fetch_dest = None;
        revalidate.content_type = None;
        revalidate.accept = Some("text/html,application/xhtml+xml");
        assert!(
            classify_visit(&revalidate).is_some(),
            "304 counts with HTML Accept"
        );

        let mut revalidate_json = request("Mozilla/5.0 Chrome/131.0", "/api");
        revalidate_json.status = 304;
        revalidate_json.sec_fetch_dest = None;
        revalidate_json.content_type = None;
        revalidate_json.accept = Some("application/json");
        assert!(
            classify_visit(&revalidate_json).is_none(),
            "304 without HTML Accept is not a view"
        );

        let mut pdf = request("Mozilla/5.0 Chrome/131.0", "/report.pdf");
        pdf.content_type = Some("application/pdf");
        assert!(classify_visit(&pdf).is_none(), "PDF downloads do not count");

        let mut json = request("Mozilla/5.0 Chrome/131.0", "/data.json");
        json.content_type = Some("application/json; charset=utf-8");
        assert!(
            classify_visit(&json).is_none(),
            "JSON is not a document view"
        );

        let mut html_no_accept = request("Mozilla/5.0 Chrome/131.0", "/page");
        html_no_accept.accept = None;
        html_no_accept.sec_fetch_dest = None;
        assert!(
            classify_visit(&html_no_accept).is_some(),
            "HTML response counts without an Accept header"
        );

        let mut missing_ct = request("Mozilla/5.0 Chrome/131.0", "/page");
        missing_ct.content_type = None;
        assert!(
            classify_visit(&missing_ct).is_none(),
            "200 without an HTML Content-Type is not a document view"
        );

        let monitor = request("Pingdom.com_bot_version_1.4", "/post");
        assert!(classify_visit(&monitor).is_none(), "monitors are dropped");

        let bot = request("GPTBot/1.2", "/post");
        let bot = classify_visit(&bot).expect("bots count");
        assert_eq!(bot.traffic(), "bot");
        assert_eq!(bot.bot_label, "GPTBot");
        assert_eq!(bot.bot_group, "ai");
    }

    #[test]
    fn referrer_and_country_helpers() {
        assert_eq!(
            visit_referrer_of(Some("https://www.example.com/a"), "example.com"),
            ""
        );
        assert_eq!(
            visit_referrer_of(
                Some("https://news.ycombinator.com/item?id=1"),
                "blog.example.com"
            ),
            "news.ycombinator.com"
        );
        assert_eq!(
            visit_referrer_of(Some("javascript:alert(1)"), "blog.example.com"),
            ""
        );
        assert_eq!(visit_referrer_of(None, "blog.example.com"), "");
        assert_eq!(
            visit_referrer_of(Some("http://[::1]:8080/x"), "blog.example.com"),
            "[::1]"
        );
        assert_eq!(
            visit_referrer_of(Some("http://[::1]:8080/x"), "[::1]"),
            "",
            "IPv6 referrer compares same-host correctly"
        );
        assert_eq!(normalize_visit_host("[::1]:8443"), "[::1]");
        assert_eq!(visit_country_of(Some("us")), "US");
        assert_eq!(visit_country_of(Some("XX")), "");
        assert_eq!(visit_country_of(Some("T1")), "");
        assert_eq!(visit_country_of(None), "");
    }

    async fn seed_app(pool: &SqlitePool, id: &str) {
        let ts = "2026-11-13T07:00:00.000Z";
        sqlx::query(
            "INSERT INTO app (id, slug, name, subdomain, git_prefix, fleet_bucket, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'g', 'b', ?, ?)",
        )
        .bind(id)
        .bind(id)
        .bind(id)
        .bind(format!("{id}.localhost"))
        .bind(ts)
        .bind(ts)
        .execute(pool)
        .await
        .expect("app");
    }

    fn view(path: &str, ua: &str) -> VisitView {
        let parsed = parse_user_agent(Some(ua), None, None);
        VisitView {
            host: "blog.example.com".into(),
            path: path.into(),
            kind: "document",
            bot_label: parsed.bot_label,
            bot_group: parsed.group,
            referrer: "google.com".into(),
            country: "DE".into(),
            device: parsed.device,
            browser: parsed.browser,
            user_agent: ua.to_string(),
        }
    }

    #[tokio::test]
    async fn record_bounds_keys_and_cells_and_groups() {
        let db = FileDb::new().await;
        let pool = &db.pool;
        seed_app(pool, "app-1").await;
        let hour = "2026-11-13T07:00:00Z";
        let day = 20_000i64;
        let mut conn = pool.acquire().await.expect("conn");
        // 120 distinct paths: 100 kept, the rest fold into (other).
        for i in 0..120 {
            let v = view(&format!("/p{i:03}"), "Mozilla/5.0 Chrome/131.0");
            record_visit(&mut conn, "app-1", "", hour, day, &v)
                .await
                .expect("record");
        }
        let kept: i64 = sqlx::query_scalar(
            "SELECT COUNT(DISTINCT path) FROM metrics.traffic_visit_hour \
             WHERE app_id='app-1' AND environment_id='' AND path <> '(other)'",
        )
        .fetch_one(&mut *conn)
        .await
        .expect("count");
        assert_eq!(kept, 100, "path cap is 100 keys per hour");
        let other: i64 = sqlx::query_scalar(
            "SELECT SUM(views) FROM metrics.traffic_visit_hour \
             WHERE app_id='app-1' AND path = '(other)'",
        )
        .fetch_one(&mut *conn)
        .await
        .expect("other");
        assert_eq!(other, 20, "overflow views land in (other)");

        // The per-hour cell cap (500) folds new cells into coarse rows.
        let mut total_views: i64 = 120;
        let path = "/p000";
        for i in 0..700 {
            // 100 distinct user agents x referrers fit the per-dim caps, so
            // their combinations reach the per-hour cell cap.
            let ua = format!("Agent{}", i % 100);
            let mut v = view(path, "Mozilla/5.0 Chrome/131.0");
            v.user_agent = ua;
            v.referrer = format!("ref{}.example", i / 100);
            record_visit(&mut conn, "app-1", "", hour, day, &v)
                .await
                .expect("record");
            total_views += 1;
        }
        let cells: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM metrics.traffic_visit_hour WHERE app_id='app-1'",
        )
        .fetch_one(&mut *conn)
        .await
        .expect("cells");
        assert!(
            cells <= MAX_VISIT_CELLS_PER_HOUR + 8,
            "cells stay bounded per hour, got {cells}"
        );
        let sum: i64 = sqlx::query_scalar(
            "SELECT SUM(views) FROM metrics.traffic_visit_hour WHERE app_id='app-1'",
        )
        .fetch_one(&mut *conn)
        .await
        .expect("sum");
        assert_eq!(sum, total_views, "no view is lost to folding");

        // The key budget resets on the next hour instead of staying exhausted
        // for the rest of the UTC day.
        let next_hour = hour_stamp(20_000 * 86_400 + 8 * 3600);
        for i in 0..120 {
            let v = view(&format!("/n{i:03}"), "Mozilla/5.0 Chrome/131.0");
            record_visit(&mut conn, "app-1", "", &next_hour, day, &v)
                .await
                .expect("record next hour");
        }
        let next_kept: i64 = sqlx::query_scalar(
            "SELECT COUNT(DISTINCT path) FROM metrics.traffic_visit_hour \
             WHERE app_id='app-1' AND bucket_hour = ? AND path <> '(other)'",
        )
        .bind(&next_hour)
        .fetch_one(&mut *conn)
        .await
        .expect("next hour count");
        assert_eq!(next_kept, 100, "each hour gets its own 100-key budget");
        let next_other: i64 = sqlx::query_scalar(
            "SELECT SUM(views) FROM metrics.traffic_visit_hour \
             WHERE app_id='app-1' AND bucket_hour = ? AND path = '(other)'",
        )
        .bind(&next_hour)
        .fetch_one(&mut *conn)
        .await
        .expect("next hour other");
        assert_eq!(next_other, 20);

        // The analytics switch gates writes in the access-log hook.
        assert!(analytics_enabled(&mut conn, "app-1")
            .await
            .expect("default on"));
        crate::db::set_browser_telemetry(pool, "app-1", false, "test")
            .await
            .expect("off");
        assert!(!analytics_enabled(&mut conn, "app-1").await.expect("off"));
    }

    #[tokio::test]
    async fn breakdown_and_top_queries_group_by_requested_columns() {
        let db = FileDb::new().await;
        let pool = &db.pool;
        seed_app(pool, "app-2").await;
        let hour = hour_stamp(20_000 * 86_400 + 7 * 3600);
        let day = 20_000;
        let mut conn = pool.acquire().await.expect("conn");
        for (path, ua, n) in [
            ("/a", "Chrome/131.0", 2i64),
            ("/a", "Safari/605.1.15", 1),
            ("/b", "Chrome/131.0", 1),
        ] {
            let mut v = view(path, ua);
            v.user_agent = ua.to_string();
            for _ in 0..n {
                record_visit(&mut conn, "app-2", "", &hour, day, &v)
                    .await
                    .expect("record");
            }
        }
        let filter = VisitFilter::default();
        let by_path = load_breakdown(
            pool,
            "app-2",
            &hour,
            &filter,
            &[VisitBreakdownColumn::Path],
            10,
        )
        .await
        .expect("by path");
        assert_eq!(by_path.len(), 2);
        assert_eq!(by_path[0].path.as_deref(), Some("/a"));
        assert_eq!(by_path[0].views, 3);
        assert!(by_path[0].user_agent.is_none());
        let by_ua = load_breakdown(
            pool,
            "app-2",
            &hour,
            &filter,
            &[VisitBreakdownColumn::UserAgent],
            10,
        )
        .await
        .expect("by ua");
        assert_eq!(by_ua.len(), 2);
        assert_eq!(by_ua[0].user_agent.as_deref(), Some("Chrome/131.0"));
        assert_eq!(by_ua[0].views, 3);
        let by_both = load_breakdown(
            pool,
            "app-2",
            &hour,
            &filter,
            &[VisitBreakdownColumn::Path, VisitBreakdownColumn::UserAgent],
            10,
        )
        .await
        .expect("by both");
        assert_eq!(by_both.len(), 3);
        assert_eq!(by_both[0].path.as_deref(), Some("/a"));
        assert_eq!(by_both[0].user_agent.as_deref(), Some("Chrome/131.0"));
        assert_eq!(by_both[0].views, 2);
        let top = load_top(pool, "app-2", &hour, &filter, VisitTopList::Page, 10)
            .await
            .expect("top pages");
        assert_eq!(top, vec![("/a".to_string(), 3), ("/b".to_string(), 1)]);

        // Series aggregate into the requested bucket size and include bot
        // label rows.
        let mut bot = view("/a", "GPTBot/1.2");
        bot.user_agent = "GPTBot/1.2".into();
        record_visit(&mut conn, "app-2", "", &hour, day, &bot)
            .await
            .expect("bot");
        let (totals, bots) = load_series(pool, "app-2", &hour, 3600, &filter)
            .await
            .expect("series");
        let human_doc: i64 = totals
            .iter()
            .filter(|row| row.kind == "document" && row.traffic == "human")
            .map(|row| row.views)
            .sum();
        assert_eq!(human_doc, 4);
        let bot_doc: i64 = totals
            .iter()
            .filter(|row| row.kind == "document" && row.traffic == "bot")
            .map(|row| row.views)
            .sum();
        assert_eq!(bot_doc, 1);
        assert_eq!(bots.len(), 1);
        assert_eq!(bots[0].bot_label, "GPTBot");
        assert_eq!(bots[0].bot_group, "ai");
        assert_eq!(bots[0].views, 1);
    }

    #[tokio::test]
    async fn beacon_navs_need_a_document_path_and_do_not_register_keys() {
        let db = FileDb::new().await;
        let pool = &db.pool;
        seed_app(pool, "app-beacon").await;
        let hour = hour_stamp(20_000 * 86_400 + 7 * 3600);
        let next_hour = hour_stamp(20_000 * 86_400 + 8 * 3600);
        let day = 20_000;
        let mut conn = pool.acquire().await.expect("conn");

        // A nav to a path never served as a document view is dropped before
        // touching the table (no keys, no cells).
        let never = nav_visit(
            "blog.example.com",
            "/never",
            "https://forged.example/",
            "ForgeAgent/1.0",
            None,
            Some("?1"),
            Some("\"Brave\";v=\"1\""),
        );
        assert!(
            !record_beacon_nav(&mut conn, "app-beacon", "", &hour, day, &never)
                .await
                .expect("gate")
        );
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM metrics.traffic_visit_hour WHERE app_id='app-beacon'",
        )
        .fetch_one(&mut *conn)
        .await
        .expect("count");
        assert_eq!(count, 0, "unserved beacon path writes nothing");

        // Serve /app as a document, then a beacon nav for /app in a later
        // hour: accepted, keeps the validated path, folds forged new
        // referrer/user-agent keys into (other), and forwards Sec-CH-UA.
        let doc = view("/app", "Mozilla/5.0 Chrome/131.0");
        record_visit(&mut conn, "app-beacon", "", &hour, day, &doc)
            .await
            .expect("doc");
        let nav = nav_visit(
            "blog.example.com",
            "/app",
            "https://forged.example/",
            "Mozilla/5.0 Chrome/131.0 Safari/537.36",
            None,
            Some("?1"),
            Some("\"Brave\";v=\"131\""),
        );
        assert!(
            record_beacon_nav(&mut conn, "app-beacon", "", &next_hour, day, &nav)
                .await
                .expect("nav accepted")
        );
        let row: (String, String, String, String, String, String) = sqlx::query_as(
            "SELECT kind, path, referrer, user_agent, device, browser \
             FROM metrics.traffic_visit_hour \
             WHERE app_id='app-beacon' AND bucket_hour = ? AND kind = 'nav'",
        )
        .bind(&next_hour)
        .fetch_one(&mut *conn)
        .await
        .expect("nav row");
        assert_eq!(
            row,
            (
                "nav".to_string(),
                "/app".to_string(),
                OTHER_KEY.to_string(),
                OTHER_KEY.to_string(),
                "mobile".to_string(),
                "Brave".to_string(),
            )
        );
        let leaked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM metrics.traffic_visit_key \
             WHERE app_id='app-beacon' AND key IN ('forged.example', 'Mozilla/5.0 Chrome/131.0 Safari/537.36')",
        )
        .fetch_one(&mut *conn)
        .await
        .expect("keys");
        assert_eq!(leaked, 0, "beacon cannot register new dimension keys");
        let next_path_key: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM metrics.traffic_visit_key \
             WHERE app_id='app-beacon' AND bucket_hour = ? AND dim = 'path'",
        )
        .bind(&next_hour)
        .fetch_one(&mut *conn)
        .await
        .expect("path key");
        assert_eq!(
            next_path_key, 0,
            "validated beacon path is kept without spending the key budget"
        );
    }
}
