//! Visit analytics routes for the stock `void` CLI (`void project analytics`).
//!
//! Wire (stock `void` 1.17.1, `V:cli/analytics.ts`,
//! `V:cli/analytics-api-types.ts`):
//! - `GET /projects/:id/analytics?range&traffic&host&path` ->
//!   `ProjectAnalyticsBody`
//! - `GET /projects/:id/analytics/breakdown?by&range&traffic&limit&host&path`
//!   -> `ProjectAnalyticsBreakdownBody`
//! - `PUT /projects/:id/analytics/settings {enabled}` ->
//!   `{projectId, enabled}`
//!
//! Reads require `project:read`; the setting requires `project:deploy` (the
//! CLI's "settings" permission) and is audited. Data comes from the bounded
//! visit table (`db::traffic_visit`), written by the access-log tail and the
//! SPA pageview beacon; the project's analytics switch is the existing durable
//! `project_browser_telemetry` setting. Reports cover production only
//! (`environment_id = ''`), matching Void's exclusion of previews.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::{
    body::Bytes,
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::{
    authority::{self, Access, Scope},
    db::{
        self,
        traffic_visit::{self, VisitBreakdownColumn, VisitFilter, VisitTopList},
    },
    models::App,
    service, AppState,
};

use super::{err, projects::app_scoped};

/// `23_000` style spread over the report's buckets.
struct RangeSpec {
    id: &'static str,
    bucket_seconds: i64,
    buckets: usize,
}

fn range_spec(id: &str) -> Option<RangeSpec> {
    Some(match id {
        "24h" => RangeSpec {
            id: "24h",
            bucket_seconds: 3600,
            buckets: 24,
        },
        "7d" => RangeSpec {
            id: "7d",
            bucket_seconds: 6 * 3600,
            buckets: 28,
        },
        "30d" => RangeSpec {
            id: "30d",
            bucket_seconds: 86_400,
            buckets: 30,
        },
        "90d" => RangeSpec {
            id: "90d",
            bucket_seconds: 86_400,
            buckets: 90,
        },
        _ => return None,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Traffic {
    Human,
    Bots,
    All,
}

impl Traffic {
    #[allow(clippy::result_large_err)]
    fn parse(raw: Option<&str>) -> Result<Self, Response> {
        match raw.filter(|v| !v.is_empty()).unwrap_or("human") {
            "human" => Ok(Self::Human),
            "bots" | "bot" => Ok(Self::Bots),
            "all" => Ok(Self::All),
            _ => Err(invalid_param("traffic", "Use one of human, bots or all.")),
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Bots => "bots",
            Self::All => "all",
        }
    }
    /// Value for the `traffic` column of the bounded visit table.
    fn sql(self) -> Option<&'static str> {
        match self {
            Self::Human => Some("human"),
            Self::Bots => Some("bot"),
            Self::All => None,
        }
    }
}

struct Window {
    spec: RangeSpec,
    first: i64,
    to: i64,
    buckets: Vec<i64>,
}

fn visit_window(spec: RangeSpec, now: i64) -> Window {
    let size = spec.bucket_seconds;
    let last = now.div_euclid(size) * size;
    let first = last - (spec.buckets as i64 - 1) * size;
    let buckets = (0..spec.buckets as i64)
        .map(|index| first + index * size)
        .collect();
    Window {
        spec,
        first,
        to: now,
        buckets,
    }
}

fn fmt_time(secs: i64) -> String {
    DateTime::<Utc>::from_timestamp(secs, 0)
        .map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

fn invalid_param(name: &str, message: &str) -> Response {
    err(
        StatusCode::BAD_REQUEST,
        &format!("invalid {name} parameter"),
        message.to_string(),
    )
}

fn unavailable() -> Response {
    err(
        StatusCode::SERVICE_UNAVAILABLE,
        "analytics unavailable",
        "analytics is temporarily unavailable".into(),
    )
}

#[allow(clippy::result_large_err)]
fn parse_range(raw: Option<&str>) -> Result<RangeSpec, Response> {
    let id = raw.filter(|v| !v.is_empty()).unwrap_or("7d");
    range_spec(id).ok_or_else(|| invalid_param("range", "Use one of 24h, 7d, 30d or 90d."))
}

/// A path filter: starts with `/`, at most 1024 UTF-8 bytes, no control
/// characters (Void's validation).
fn valid_visit_path(path: &str) -> bool {
    if !path.starts_with('/') || path.len() > 1024 {
        return false;
    }
    !path.chars().any(|c| {
        let code = c as u32;
        code < 0x20 || (0x7f..=0x9f).contains(&code)
    })
}

#[allow(clippy::result_large_err)]
fn parse_path(raw: Option<String>) -> Result<Option<String>, Response> {
    let Some(path) = raw.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if !valid_visit_path(&path) {
        return Err(invalid_param(
            "path",
            "Use a path that starts with \"/\", has no control characters and is at most 1024 bytes.",
        ));
    }
    Ok(Some(path))
}

#[allow(clippy::result_large_err)]
fn parse_breakdown_by(raw: Option<&str>) -> Result<Vec<VisitBreakdownColumn>, Response> {
    match raw.unwrap_or("") {
        "path" => Ok(vec![VisitBreakdownColumn::Path]),
        "userAgent" => Ok(vec![VisitBreakdownColumn::UserAgent]),
        "path,userAgent" => Ok(vec![
            VisitBreakdownColumn::Path,
            VisitBreakdownColumn::UserAgent,
        ]),
        _ => Err(invalid_param(
            "by",
            "Use one of path, userAgent or path,userAgent.",
        )),
    }
}

/// `limit`: whole number 1..=1000, default 100.
#[allow(clippy::result_large_err)]
fn parse_breakdown_limit(raw: Option<&str>) -> Result<i64, Response> {
    let Some(value) = raw.filter(|v| !v.is_empty()) else {
        return Ok(100);
    };
    if value.len() > 4 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid_param("limit", "Use a whole number from 1 to 1000."));
    }
    let limit: i64 = value.parse().unwrap_or(0);
    if (1..=1000).contains(&limit) {
        Ok(limit)
    } else {
        Err(invalid_param("limit", "Use a whole number from 1 to 1000."))
    }
}

fn host_of_url(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split('/').next().unwrap_or(rest);
    let host = if let Some(after) = authority.strip_prefix('[') {
        after.split(']').next().unwrap_or(after)
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// The hosts dispatch can record for this project: its public host plus every
/// claimed custom domain, lowercased and deduplicated.
async fn project_hosts(state: &AppState, app: &App) -> Vec<String> {
    let mut hosts = Vec::new();
    let public = host_of_url(&state.config.public_app_url(&app.subdomain));
    if !public.is_empty() {
        hosts.push(public);
    }
    for domain in db::list_domains_for(&state.pool, &app.id)
        .await
        .unwrap_or_default()
    {
        let host = domain.hostname.trim_end_matches('.').to_ascii_lowercase();
        if !host.is_empty() && !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    hosts
}

struct ReadScope {
    hosts: Vec<String>,
    host: Option<String>,
    enabled: bool,
}

#[allow(clippy::result_large_err)]
async fn read_scope(
    state: &AppState,
    app: &App,
    host_param: Option<String>,
) -> Result<ReadScope, Response> {
    let hosts = project_hosts(state, app).await;
    let enabled = db::get_browser_telemetry(&state.pool, &app.id)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "void analytics setting read failed");
            unavailable()
        })?;
    let host = host_param
        .map(|h| h.to_ascii_lowercase())
        .filter(|h| !h.is_empty());
    if let Some(host) = &host {
        if !hosts.contains(host) {
            return Err(invalid_param(
                "host",
                &format!("Use one of this project's hosts: {}.", hosts.join(", ")),
            ));
        }
    }
    Ok(ReadScope {
        hosts,
        host,
        enabled,
    })
}

fn without_www(host: &str) -> &str {
    host.strip_prefix("www.").unwrap_or(host)
}

struct BotLabel {
    key: String,
    name: String,
    category: String,
    views: i64,
}

/// Keep the top `limit` bot labels by views (ties by name) and fold the rest
/// into one `other` entry; a label's category is the group it was seen with
/// most (`foldBotLabels` in Void's `visit-queries.ts`).
fn fold_bot_labels(
    label_groups: &BTreeMap<String, BTreeMap<String, i64>>,
    limit: usize,
) -> Vec<BotLabel> {
    let mut labels: Vec<BotLabel> = Vec::with_capacity(label_groups.len() + 1);
    for (key, groups) in label_groups {
        let mut views = 0i64;
        let mut category = "other".to_string();
        let mut category_views = -1i64;
        for (group, group_views) in groups {
            views += *group_views;
            if *group_views > category_views {
                category = group.clone();
                category_views = *group_views;
            }
        }
        labels.push(BotLabel {
            key: key.clone(),
            name: key.clone(),
            category,
            views,
        });
    }
    labels.sort_by(|a, b| b.views.cmp(&a.views).then_with(|| a.key.cmp(&b.key)));
    let rest = if labels.len() > limit {
        labels.split_off(limit)
    } else {
        Vec::new()
    };
    if !rest.is_empty() {
        let rest_views = rest.iter().map(|label| label.views).sum();
        labels.push(BotLabel {
            key: "other".to_string(),
            name: "Other bots".to_string(),
            category: "other".to_string(),
            views: rest_views,
        });
    }
    labels
}

#[derive(Deserialize)]
pub struct AnalyticsQuery {
    pub(crate) range: Option<String>,
    pub(crate) traffic: Option<String>,
    pub(crate) host: Option<String>,
    pub(crate) path: Option<String>,
}

#[derive(Deserialize)]
pub struct BreakdownQuery {
    range: Option<String>,
    traffic: Option<String>,
    host: Option<String>,
    path: Option<String>,
    by: Option<String>,
    limit: Option<String>,
}

/// Short-TTL response cache for analytics reports: repeated polls of the same
/// project/range/filter reuse the computed body for 60 s (upstream Void does
/// the same) instead of rescanning up to 90 days of the shared SQLite pool.
/// The setting fields (`enabled`/`settingPending`) are always live and
/// overwritten on every response; expired entries are kept briefly for stale
/// fallback when a query fails, and the map is capped.
const REPORT_CACHE_TTL: Duration = Duration::from_secs(60);
const REPORT_CACHE_KEEP: Duration = Duration::from_secs(600);
const REPORT_CACHE_MAX_ENTRIES: usize = 256;
/// Total serialized bytes pinned by cached report bodies (breakdowns at
/// `limit=1000` can be ~1 MB each, so the entry count alone is not enough).
const REPORT_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq, Hash)]
struct ReportCacheKey {
    app_id: String,
    report: &'static str,
    range: &'static str,
    host: Option<String>,
    path: Option<String>,
    traffic: &'static str,
    hosts: Vec<String>,
    by: Vec<&'static str>,
    limit: i64,
}

#[derive(Clone)]
struct ReportCacheEntry {
    body: Value,
    inserted: Instant,
    seq: u64,
    cached_at: DateTime<Utc>,
    bytes: usize,
}

static REPORT_CACHE: LazyLock<Mutex<HashMap<ReportCacheKey, ReportCacheEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static REPORT_CACHE_SEQ: AtomicU64 = AtomicU64::new(0);

#[allow(clippy::too_many_arguments)]
fn report_cache_key(
    app_id: &str,
    report: &'static str,
    range: &'static str,
    host: Option<&str>,
    path: Option<&str>,
    traffic: &'static str,
    hosts: &[String],
    by: &[VisitBreakdownColumn],
    limit: i64,
) -> ReportCacheKey {
    ReportCacheKey {
        app_id: app_id.to_string(),
        report,
        range,
        host: host.map(str::to_string),
        path: path.map(str::to_string),
        traffic,
        hosts: hosts.to_vec(),
        by: by.iter().map(|column| column.id()).collect(),
        limit,
    }
}

fn report_cache_get_fresh(key: &ReportCacheKey) -> Option<Value> {
    let guard = REPORT_CACHE.lock().ok()?;
    let entry = guard.get(key)?;
    (entry.inserted.elapsed() < REPORT_CACHE_TTL).then(|| entry.body.clone())
}

fn report_cache_get_stale(key: &ReportCacheKey) -> Option<(Value, DateTime<Utc>)> {
    let guard = REPORT_CACHE.lock().ok()?;
    let entry = guard.get(key)?;
    (entry.inserted.elapsed() < REPORT_CACHE_KEEP).then(|| (entry.body.clone(), entry.cached_at))
}

fn report_cache_put(key: ReportCacheKey, body: &Value) {
    let Ok(mut guard) = REPORT_CACHE.lock() else {
        return;
    };
    report_cache_put_into(
        &mut guard,
        key,
        body,
        REPORT_CACHE_MAX_BYTES,
        REPORT_CACHE_MAX_ENTRIES,
    );
}

/// Insert one cached body into `cache`, refusing bodies larger than
/// `max_bytes` and evicting oldest entries until both the summed serialized
/// byte budget and the entry count fit.
fn report_cache_put_into(
    cache: &mut HashMap<ReportCacheKey, ReportCacheEntry>,
    key: ReportCacheKey,
    body: &Value,
    max_bytes: usize,
    max_entries: usize,
) {
    let bytes = serde_json::to_vec(body).map_or(usize::MAX, |v| v.len());
    if bytes > max_bytes {
        return;
    }
    let now = Instant::now();
    cache.retain(|_, entry| now.duration_since(entry.inserted) < REPORT_CACHE_KEEP);
    cache.remove(&key);
    let mut total: usize = cache.values().map(|entry| entry.bytes).sum();
    while total.saturating_add(bytes) > max_bytes || cache.len() >= max_entries {
        let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, entry)| (entry.inserted, entry.seq))
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        if let Some(removed) = cache.remove(&oldest) {
            total = total.saturating_sub(removed.bytes);
        }
    }
    cache.insert(
        key,
        ReportCacheEntry {
            body: body.clone(),
            inserted: now,
            seq: REPORT_CACHE_SEQ.fetch_add(1, Ordering::Relaxed),
            cached_at: Utc::now(),
            bytes,
        },
    );
}

fn cached_response(mut body: Value, enabled: bool) -> Response {
    body["enabled"] = json!(enabled);
    body["settingPending"] = json!(false);
    (StatusCode::OK, Json(body)).into_response()
}

/// On a report query failure serve the last cached body (marked `stale` with
/// the stock CLI's `rate_limited` shape) when there is one, else 503.
fn report_error_response(key: &ReportCacheKey, enabled: bool) -> Response {
    if let Some((mut body, cached_at)) = report_cache_get_stale(key) {
        body["enabled"] = json!(enabled);
        body["settingPending"] = json!(false);
        body["stale"] = json!({
            "cachedAt": cached_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "reason": "rate_limited",
            "retryAfterSeconds": REPORT_CACHE_TTL.as_secs(),
        });
        return (StatusCode::OK, Json(body)).into_response();
    }
    unavailable()
}

async fn top_list(
    state: &AppState,
    app_id: &str,
    since_hour: &str,
    filters: &VisitFilter<'_>,
    list: VisitTopList,
    limit: i64,
) -> Result<Vec<(String, i64)>, ()> {
    traffic_visit::load_top(&state.pool, app_id, since_hour, filters, list, limit)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "void analytics top-list query failed");
        })
}

/// The report behind both the stock-`void` handler and the Farol dashboard
/// route: parses the range/traffic filters, resolves the project's host scope
/// and builds the shared analytics JSON (cached like the CLI report).
#[allow(clippy::result_large_err)]
pub(crate) async fn report(
    state: &AppState,
    access: &Access,
    id: &str,
    query: AnalyticsQuery,
) -> Result<Value, Response> {
    let app = match app_scoped(&state.pool, access, Scope::ProjectRead, id).await {
        Ok(app) => app,
        Err(res) => return Err(res),
    };
    let range = match parse_range(query.range.as_deref()) {
        Ok(range) => range,
        Err(res) => return Err(res),
    };
    let traffic = match Traffic::parse(query.traffic.as_deref()) {
        Ok(traffic) => traffic,
        Err(res) => return Err(res),
    };
    let path = match parse_path(query.path) {
        Ok(path) => path,
        Err(res) => return Err(res),
    };
    let scope = match read_scope(state, &app, query.host).await {
        Ok(scope) => scope,
        Err(res) => return Err(res),
    };
    let enabled = scope.enabled;
    let cache_key = report_cache_key(
        &app.id,
        "analytics",
        range.id,
        scope.host.as_deref(),
        path.as_deref(),
        traffic.as_str(),
        &scope.hosts,
        &[],
        0,
    );
    if let Some(mut body) = report_cache_get_fresh(&cache_key) {
        body["enabled"] = json!(enabled);
        body["settingPending"] = json!(false);
        return Ok(body);
    }
    let now = Utc::now().timestamp();
    let window = visit_window(range, now);
    let since_hour = traffic_visit::hour_stamp(window.first);
    let series_filters = VisitFilter {
        host: scope.host.as_deref(),
        path: path.as_deref(),
        traffic: None,
    };
    let (series_totals, series_bots) = match traffic_visit::load_series(
        &state.pool,
        &app.id,
        &since_hour,
        window.spec.bucket_seconds,
        &series_filters,
    )
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "void analytics series query failed");
            return Err(report_error_response(&cache_key, enabled));
        }
    };

    let count = window.buckets.len();
    let mut human = vec![0i64; count];
    let mut bot = vec![0i64; count];
    let mut by_label_bucket: Vec<BTreeMap<String, i64>> =
        (0..count).map(|_| BTreeMap::new()).collect();
    let mut label_groups: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
    let mut document_views = 0i64;
    let mut nav_views = 0i64;
    for row in &series_totals {
        let rel = row.bucket - window.first;
        if rel < 0 {
            continue;
        }
        let position = (rel / window.spec.bucket_seconds) as usize;
        if position >= count {
            continue;
        }
        let views = row.views.max(0);
        if views == 0 {
            continue;
        }
        if row.traffic == "bot" {
            bot[position] += views;
        } else {
            human[position] += views;
        }
        if row.kind == "nav" {
            nav_views += views;
        } else {
            document_views += views;
        }
    }
    for row in &series_bots {
        let rel = row.bucket - window.first;
        if rel < 0 {
            continue;
        }
        let position = (rel / window.spec.bucket_seconds) as usize;
        if position >= count {
            continue;
        }
        let views = row.views.max(0);
        if views == 0 {
            continue;
        }
        let label = if row.bot_label.is_empty() {
            "Other bot".to_string()
        } else {
            row.bot_label.clone()
        };
        *by_label_bucket[position].entry(label.clone()).or_default() += views;
        let group = if row.bot_group.is_empty() {
            "other".to_string()
        } else {
            row.bot_group.clone()
        };
        *label_groups
            .entry(label)
            .or_default()
            .entry(group)
            .or_default() += views;
    }
    let human_views: i64 = human.iter().sum();
    let bot_views: i64 = bot.iter().sum();
    let total_views = human_views + bot_views;
    let times: Vec<String> = window.buckets.iter().map(|secs| fmt_time(*secs)).collect();
    let series: Vec<Value> = (0..count)
        .map(|position| {
            json!({
                "t": times[position],
                "views": human[position] + bot[position],
                "botViews": bot[position],
            })
        })
        .collect();

    let labels = fold_bot_labels(&label_groups, 6);
    let named_keys: BTreeSet<String> = labels
        .iter()
        .filter(|label| label.key != "other")
        .map(|label| label.key.clone())
        .collect();
    let has_other = labels.iter().any(|label| label.key == "other");
    let bot_series: Vec<Value> = (0..count)
        .map(|position| {
            let mut counts: Map<String, Value> = Map::new();
            for label in &labels {
                if label.key != "other" {
                    counts.insert(label.key.clone(), json!(0));
                }
            }
            if has_other {
                counts.insert("other".to_string(), json!(0));
            }
            let mut folded: BTreeMap<String, i64> = BTreeMap::new();
            for (label, views) in &by_label_bucket[position] {
                let key = if named_keys.contains(label) {
                    label.clone()
                } else if has_other {
                    "other".to_string()
                } else {
                    continue;
                };
                *folded.entry(key).or_default() += views;
            }
            for (key, views) in folded {
                counts.insert(key, json!(views));
            }
            json!({
                "t": times[position],
                "human": human[position],
                "byLabel": Value::Object(counts),
            })
        })
        .collect();
    let labels_json: Vec<Value> = labels
        .iter()
        .map(|label| {
            json!({
                "key": label.key,
                "name": label.name,
                "category": label.category,
                "views": label.views,
            })
        })
        .collect();

    let top_filters = VisitFilter {
        host: scope.host.as_deref(),
        path: path.as_deref(),
        traffic: traffic.sql(),
    };
    let top_pages = match top_list(
        state,
        &app.id,
        &since_hour,
        &top_filters,
        VisitTopList::Page,
        10,
    )
    .await
    {
        Ok(rows) => rows,
        Err(()) => return Err(report_error_response(&cache_key, enabled)),
    };
    let own_hosts: HashSet<String> = scope
        .hosts
        .iter()
        .map(|host| without_www(host).to_string())
        .collect();
    let referrer_limit = 10 + scope.hosts.len() as i64;
    let referrers_raw = match top_list(
        state,
        &app.id,
        &since_hour,
        &top_filters,
        VisitTopList::Referrer,
        referrer_limit,
    )
    .await
    {
        Ok(rows) => rows,
        Err(()) => return Err(report_error_response(&cache_key, enabled)),
    };
    let referrers: Vec<(String, i64)> = referrers_raw
        .into_iter()
        .filter(|(value, _)| value.is_empty() || !own_hosts.contains(without_www(value)))
        .take(10)
        .collect();
    let countries = match top_list(
        state,
        &app.id,
        &since_hour,
        &top_filters,
        VisitTopList::Country,
        10,
    )
    .await
    {
        Ok(rows) => rows,
        Err(()) => return Err(report_error_response(&cache_key, enabled)),
    };
    let devices = match top_list(
        state,
        &app.id,
        &since_hour,
        &top_filters,
        VisitTopList::Device,
        10,
    )
    .await
    {
        Ok(rows) => rows,
        Err(()) => return Err(report_error_response(&cache_key, enabled)),
    };
    let browsers = match top_list(
        state,
        &app.id,
        &since_hour,
        &top_filters,
        VisitTopList::Browser,
        10,
    )
    .await
    {
        Ok(rows) => rows,
        Err(()) => return Err(report_error_response(&cache_key, enabled)),
    };

    let mut body = json!({
        "projectId": app.id,
        "range": window.spec.id,
        "from": fmt_time(window.first),
        "to": fmt_time(window.to),
        "bucketSeconds": window.spec.bucket_seconds,
        "estimated": false,
        "enabled": scope.enabled,
        "settingPending": false,
        "pathsHidden": false,
        "hosts": scope.hosts,
        "filter": {
            "host": scope.host,
            "path": path,
            "traffic": traffic.as_str(),
        },
        "totals": {
            "views": total_views,
            "humanViews": human_views,
            "botViews": bot_views,
            "documentViews": document_views,
            "navViews": nav_views,
        },
        "series": series,
        "bots": {
            "labels": labels_json,
            "series": bot_series,
        },
        "topPages": top_pages
            .into_iter()
            .map(|(path, views)| json!({ "path": path, "views": views }))
            .collect::<Vec<_>>(),
        "referrers": referrers
            .into_iter()
            .map(|(host, views)| json!({ "host": host, "views": views }))
            .collect::<Vec<_>>(),
        "countries": countries
            .into_iter()
            .map(|(code, views)| json!({ "code": code, "views": views }))
            .collect::<Vec<_>>(),
        "devices": devices
            .into_iter()
            .map(|(device, views)| json!({ "device": device, "views": views }))
            .collect::<Vec<_>>(),
        "browsers": browsers
            .into_iter()
            .map(|(browser, views)| json!({ "browser": browser, "views": views }))
            .collect::<Vec<_>>(),
    });
    report_cache_put(cache_key, &body);
    body["enabled"] = json!(enabled);
    body["settingPending"] = json!(false);
    Ok(body)
}

pub async fn analytics_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Query(query): Query<AnalyticsQuery>,
) -> Response {
    match report(&state, &access, &id, query).await {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(res) => res,
    }
}

pub async fn breakdown_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Query(query): Query<BreakdownQuery>,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let by = match parse_breakdown_by(query.by.as_deref()) {
        Ok(by) => by,
        Err(res) => return res,
    };
    let range = match parse_range(query.range.as_deref()) {
        Ok(range) => range,
        Err(res) => return res,
    };
    let traffic = match Traffic::parse(query.traffic.as_deref()) {
        Ok(traffic) => traffic,
        Err(res) => return res,
    };
    let path = match parse_path(query.path) {
        Ok(path) => path,
        Err(res) => return res,
    };
    let limit = match parse_breakdown_limit(query.limit.as_deref()) {
        Ok(limit) => limit,
        Err(res) => return res,
    };
    let scope = match read_scope(&state, &app, query.host).await {
        Ok(scope) => scope,
        Err(res) => return res,
    };
    let enabled = scope.enabled;
    let cache_key = report_cache_key(
        &app.id,
        "breakdown",
        range.id,
        scope.host.as_deref(),
        path.as_deref(),
        traffic.as_str(),
        &scope.hosts,
        &by,
        limit,
    );
    if let Some(body) = report_cache_get_fresh(&cache_key) {
        return cached_response(body, enabled);
    }
    let now = Utc::now().timestamp();
    let window = visit_window(range, now);
    let since_hour = traffic_visit::hour_stamp(window.first);
    let filters = VisitFilter {
        host: scope.host.as_deref(),
        path: path.as_deref(),
        traffic: traffic.sql(),
    };
    let rows = match traffic_visit::load_breakdown(
        &state.pool,
        &app.id,
        &since_hour,
        &filters,
        &by,
        limit,
    )
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "void analytics breakdown query failed");
            return report_error_response(&cache_key, enabled);
        }
    };
    let by_names: Vec<&str> = by.iter().map(|column| column.id()).collect();
    let rows_json: Vec<Value> = rows
        .iter()
        .map(|row| {
            let mut object = Map::new();
            if by.contains(&VisitBreakdownColumn::Path) {
                object.insert(
                    "path".to_string(),
                    Value::String(row.path.clone().unwrap_or_default()),
                );
            }
            if by.contains(&VisitBreakdownColumn::UserAgent) {
                object.insert(
                    "userAgent".to_string(),
                    Value::String(row.user_agent.clone().unwrap_or_default()),
                );
            }
            object.insert("views".to_string(), json!(row.views));
            Value::Object(object)
        })
        .collect();
    let body = json!({
        "projectId": app.id,
        "range": window.spec.id,
        "from": fmt_time(window.first),
        "to": fmt_time(window.to),
        "by": by_names,
        "limit": limit,
        "estimated": false,
        "enabled": scope.enabled,
        "settingPending": false,
        "pathsHidden": false,
        "hosts": scope.hosts,
        "filter": {
            "host": scope.host,
            "path": path,
            "traffic": traffic.as_str(),
        },
        "rows": rows_json,
        "truncated": false,
    });
    report_cache_put(cache_key, &body);
    cached_response(body, enabled)
}

async fn audit_setting(pool: &sqlx::SqlitePool, access: &Access, app_id: &str, outcome: &str) {
    authority::write_audit(
        pool,
        &authority::AuditEntry {
            actor_id: access.principal_id.clone(),
            grant_id: access.grant_id.clone(),
            action: "void.project.analytics".to_string(),
            project_id: Some(app_id.to_string()),
            target_id: None,
            sha: None,
            scopes: access.scopes.clone(),
            outcome: outcome.to_string(),
        },
    )
    .await
    .ok();
}

pub async fn settings_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectDeploy, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return err(
                StatusCode::BAD_REQUEST,
                "a JSON body is required",
                "Send a JSON body such as {\"enabled\":false}.".into(),
            );
        }
    };
    let Some(enabled) = parsed
        .as_object()
        .and_then(|object| object.get("enabled"))
        .and_then(Value::as_bool)
    else {
        return err(
            StatusCode::BAD_REQUEST,
            "enabled must be a boolean",
            "Set \"enabled\" to true or false.".into(),
        );
    };
    match service::browser_telemetry::set(&state, &app.id, enabled, &access.principal_id).await {
        Ok(enabled) => {
            audit_setting(&state.pool, &access, &app.id, "ok").await;
            (
                StatusCode::OK,
                Json(json!({ "projectId": app.id, "enabled": enabled })),
            )
                .into_response()
        }
        Err(error) => {
            tracing::error!(error = %error, "void analytics setting failed");
            audit_setting(&state.pool, &access, &app.id, "failed").await;
            err(
                StatusCode::SERVICE_UNAVAILABLE,
                "analytics setting unavailable",
                "The analytics setting could not be saved. Try again.".into(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    use crate::api::tests::Harness;
    use crate::authority::{NewGrant, Resource};
    use crate::db::traffic::day_of_us;
    use crate::db::traffic_visit::{classify_visit, record_visit, VisitRequest};

    const CHROME: &str =
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0 Safari/537.36";
    const SAFARI: &str =
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 Version/18.0 Safari/605.1.15";
    const GPTBOT: &str = "Mozilla/5.0 (compatible; GPTBot/1.2; +https://openai.com/gptbot)";

    fn void_router(state: &AppState) -> axum::Router {
        crate::api::void_platform::public_router()
            .merge(crate::api::void_platform::router(state))
            .with_state(state.clone())
    }

    async fn mint(h: &Harness, scopes: Vec<Scope>, project_id: Option<&str>) -> String {
        let now = crate::models::now_iso();
        sqlx::query("INSERT OR IGNORE INTO principal (id, created_at) VALUES (?, ?)")
            .bind("void-analytics-test")
            .bind(&now)
            .execute(&h.state.pool)
            .await
            .expect("principal");
        let resource = match project_id {
            Some(project_id) => Resource::Project {
                project_id: project_id.to_string(),
            },
            None => Resource::Instance,
        };
        let (_meta, token) = authority::create_grant(
            &h.state.pool,
            &NewGrant {
                principal_id: "void-analytics-test".to_string(),
                label: "void analytics test".to_string(),
                scopes,
                resource,
                expires_at: None,
            },
        )
        .await
        .expect("grant");
        token
    }

    async fn send(
        router: &axum::Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let request = builder
            .body(match body {
                Some(body) => Body::from(body.to_string()),
                None => Body::empty(),
            })
            .expect("request");
        let response = router.clone().oneshot(request).await.expect("router");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, json)
    }

    async fn record(
        h: &Harness,
        app: &App,
        host: &str,
        path: &str,
        ua: &str,
        referrer: Option<&str>,
        country: Option<&str>,
    ) {
        let req = VisitRequest {
            method: "GET",
            path,
            host,
            status: 200,
            sec_fetch_dest: Some("document"),
            sec_fetch_mode: Some("navigate"),
            purpose: None,
            sec_purpose: None,
            x_moz: None,
            x_purpose: None,
            accept: Some("text/html"),
            referer: referrer,
            user_agent: Some(ua),
            content_type: Some("text/html; charset=utf-8"),
            country,
            sec_ch_ua_mobile: None,
            sec_ch_ua: None,
        };
        let view = classify_visit(&req).expect("view");
        let now_us = Utc::now().timestamp_micros();
        let secs = now_us / 1_000_000;
        let bucket = traffic_visit::hour_stamp(secs.div_euclid(3600) * 3600);
        let mut conn = h.state.pool.acquire().await.expect("conn");
        record_visit(&mut conn, &app.id, "", &bucket, day_of_us(now_us), &view)
            .await
            .expect("record visit");
    }

    #[tokio::test]
    async fn analytics_report_shapes_filters_and_breakdown() {
        let h = Harness::new().await;
        let app = h.seed_app("shop").await;
        let host = "shop.localhost";
        let router = void_router(&h.state);
        let token = mint(&h, vec![Scope::ProjectRead], Some(&app.id)).await;

        record(
            &h,
            &app,
            host,
            "/a",
            CHROME,
            Some("https://www.google.com/search?q=secret"),
            Some("US"),
        )
        .await;
        record(&h, &app, host, "/a", SAFARI, None, Some("DE")).await;
        record(&h, &app, host, "/b", CHROME, None, Some("US")).await;
        record(
            &h,
            &app,
            host,
            "/a",
            GPTBOT,
            Some("https://www.google.com/"),
            Some("US"),
        )
        .await;

        let uri = format!("/projects/{}/analytics?range=24h", app.id);
        let (status, body) = send(&router, "GET", &uri, Some(&token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["projectId"], app.id);
        assert_eq!(body["range"], "24h");
        assert_eq!(body["bucketSeconds"], 3600);
        assert_eq!(body["estimated"], false);
        assert_eq!(body["enabled"], true);
        assert_eq!(body["pathsHidden"], false);
        assert_eq!(body["filter"]["traffic"], "human");
        assert_eq!(body["filter"]["host"], Value::Null);
        assert_eq!(body["totals"]["views"], 4);
        assert_eq!(body["totals"]["humanViews"], 3);
        assert_eq!(body["totals"]["botViews"], 1);
        assert_eq!(body["totals"]["documentViews"], 4);
        assert_eq!(body["totals"]["navViews"], 0);
        let series = body["series"].as_array().expect("series");
        assert_eq!(series.len(), 24);
        let last = series.last().expect("last");
        assert_eq!(last["views"], 4);
        assert_eq!(last["botViews"], 1);
        assert_eq!(body["bots"]["labels"][0]["key"], "GPTBot");
        assert_eq!(body["bots"]["labels"][0]["category"], "ai");
        assert_eq!(body["bots"]["labels"][0]["views"], 1);
        assert_eq!(
            body["bots"]["series"].as_array().expect("bot series").len(),
            24
        );
        assert!(body["hosts"]
            .as_array()
            .expect("hosts")
            .contains(&json!(host)));
        // Default --traffic human filters only the top lists.
        let pages = body["topPages"].as_array().expect("pages");
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0]["path"], "/a");
        assert_eq!(pages[0]["views"], 2);
        let refs = body["referrers"].as_array().expect("referrers");
        assert_eq!(refs[0]["host"], "");
        assert_eq!(refs[0]["views"], 2);
        assert_eq!(refs[1]["host"], "google.com");
        assert_eq!(refs[1]["views"], 1);
        assert_eq!(body["countries"][0], json!({"code": "US", "views": 2}));
        assert_eq!(body["devices"][0], json!({"device": "desktop", "views": 3}));
        assert_eq!(
            body["browsers"][0],
            json!({"browser": "Chrome", "views": 2})
        );

        // --traffic bots filters the top lists to bots only; totals keep both.
        let uri = format!(
            "/projects/{}/analytics?range=24h&traffic=bots&host={host}",
            app.id
        );
        let (status, body) = send(&router, "GET", &uri, Some(&token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["filter"]["traffic"], "bots");
        assert_eq!(body["filter"]["host"], host);
        assert_eq!(body["totals"]["views"], 4);
        assert_eq!(body["topPages"], json!([{"path": "/a", "views": 1}]));
        assert_eq!(body["countries"], json!([{"code": "US", "views": 1}]));
        assert_eq!(body["devices"], json!([{"device": "bot", "views": 1}]));
        assert_eq!(body["browsers"], json!([{"browser": "Bot", "views": 1}]));

        // --path narrows the whole report (series and totals too).
        let uri = format!(
            "/projects/{}/analytics?range=24h&path=/a&traffic=all",
            app.id
        );
        let (status, body) = send(&router, "GET", &uri, Some(&token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["filter"]["path"], "/a");
        assert_eq!(body["totals"]["views"], 3);
        assert_eq!(body["totals"]["humanViews"], 2);
        assert_eq!(body["totals"]["botViews"], 1);
        assert_eq!(body["topPages"], json!([{"path": "/a", "views": 3}]));
        assert_eq!(body["countries"][0], json!({"code": "US", "views": 2}));

        // Breakdown by path and user agent, raw user agent included.
        let uri = format!(
            "/projects/{}/analytics/breakdown?by=path,userAgent&range=24h&traffic=all",
            app.id
        );
        let (status, body) = send(&router, "GET", &uri, Some(&token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["by"], json!(["path", "userAgent"]));
        assert_eq!(body["limit"], 100);
        assert_eq!(body["enabled"], true);
        assert_eq!(body["truncated"], false);
        let rows = body["rows"].as_array().expect("rows");
        assert_eq!(rows.len(), 4);
        let bot_pair = rows
            .iter()
            .find(|row| row["userAgent"] == GPTBOT)
            .expect("bot user agent row");
        assert_eq!(bot_pair["path"], "/a");
        assert_eq!(bot_pair["views"], 1);

        let uri = format!(
            "/projects/{}/analytics/breakdown?by=path&range=24h&limit=1",
            app.id
        );
        let (status, body) = send(&router, "GET", &uri, Some(&token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["by"], json!(["path"]));
        assert_eq!(body["limit"], 1);
        let rows = body["rows"].as_array().expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["path"], "/a");
        assert_eq!(rows[0]["views"], 2, "human default excludes the bot view");
        assert!(rows[0].get("userAgent").is_none());

        let uri = format!("/projects/{}/analytics/breakdown?by=ua", app.id);
        let (status, body) = send(&router, "GET", &uri, Some(&token), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid by parameter");

        // Parameter validation mirrors the platform messages.
        for (query, error) in [
            ("range=1h", "invalid range parameter"),
            ("traffic=humans", "invalid traffic parameter"),
            ("path=no-slash", "invalid path parameter"),
            ("host=evil.example", "invalid host parameter"),
        ] {
            let uri = format!("/projects/{}/analytics?{query}", app.id);
            let (status, body) = send(&router, "GET", &uri, Some(&token), None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
            assert_eq!(body["error"], error, "{query}");
        }
        for (query, error) in [
            ("by=path&limit=0", "invalid limit parameter"),
            ("by=path&limit=1001", "invalid limit parameter"),
            ("by=path&limit=x", "invalid limit parameter"),
            ("by=path&range=x", "invalid range parameter"),
        ] {
            let uri = format!("/projects/{}/analytics/breakdown?{query}", app.id);
            let (status, body) = send(&router, "GET", &uri, Some(&token), None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
            assert_eq!(body["error"], error, "{query}");
        }
    }

    #[tokio::test]
    async fn analytics_report_cache_updates_setting_and_has_stale_fallback() {
        let h = Harness::new().await;
        let app = h.seed_app("cache").await;
        let host = "cache.localhost";
        let router = void_router(&h.state);
        let read_token = mint(&h, vec![Scope::ProjectRead], Some(&app.id)).await;
        let deploy_token = mint(&h, vec![Scope::ProjectDeploy], Some(&app.id)).await;
        record(&h, &app, host, "/a", CHROME, None, Some("US")).await;

        let uri = format!("/projects/{}/analytics?range=24h", app.id);
        let (status, first) = send(&router, "GET", &uri, Some(&read_token), None).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["totals"]["views"], 1);

        // A second view inside the TTL is hidden by the cached report.
        record(&h, &app, host, "/a", CHROME, None, Some("US")).await;
        let (status, cached) = send(&router, "GET", &uri, Some(&read_token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cached["totals"]["views"], 1, "cached within 60s");
        assert_eq!(cached["to"], first["to"]);

        // A different filter/range key bypasses the cached entry and sees it.
        let fresh_uri = format!("/projects/{}/analytics?range=30d", app.id);
        let (status, fresh) = send(&router, "GET", &fresh_uri, Some(&read_token), None).await;
        assert_eq!(status, StatusCode::OK, "{fresh}");
        assert_eq!(fresh["totals"]["views"], 2);

        // The live setting is always current even on a cached copy.
        let settings_uri = format!("/projects/{}/analytics/settings", app.id);
        let (status, _) = send(
            &router,
            "PUT",
            &settings_uri,
            Some(&deploy_token),
            Some(r#"{"enabled":false}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, cached) = send(&router, "GET", &uri, Some(&read_token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cached["enabled"], false, "setting is live on cache hit");
        assert_eq!(cached["totals"]["views"], 1);

        // TTL expiry + stale fallback for an internal query failure.
        let key = report_cache_key(
            "stale-test-app",
            "analytics",
            "24h",
            None,
            None,
            "human",
            &[],
            &[],
            0,
        );
        report_cache_put(
            key.clone(),
            &json!({"projectId": "stale-test-app", "totals": {"views": 7}}),
        );
        {
            let mut guard = REPORT_CACHE.lock().expect("cache");
            guard.get_mut(&key).expect("entry").inserted =
                Instant::now() - REPORT_CACHE_TTL - Duration::from_secs(1);
        }
        assert!(
            report_cache_get_fresh(&key).is_none(),
            "expired for fresh reads"
        );
        assert!(
            report_cache_get_stale(&key).is_some(),
            "kept for stale fallback"
        );
        let res = report_error_response(&key, true);
        assert_eq!(res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), 1024 * 1024)
            .await
            .expect("body");
        let body: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(body["enabled"], true);
        assert_eq!(body["stale"]["reason"], "rate_limited");
        assert_eq!(body["stale"]["retryAfterSeconds"], 60);
        REPORT_CACHE.lock().expect("cache").remove(&key);
        h.finish().await;
    }

    #[test]
    fn report_cache_byte_budget_evicts_oldest_and_skips_oversize() {
        let base = format!("cache-byte-budget-{}", crate::models::new_id());
        let key = |i: usize| {
            report_cache_key(
                &format!("{base}-{i}"),
                "breakdown",
                "30d",
                None,
                None,
                "all",
                &[],
                &[VisitBreakdownColumn::Path, VisitBreakdownColumn::UserAgent],
                1000,
            )
        };
        let body = |i: usize, size: usize| json!({"i": i, "rows": ["x".repeat(size)]});
        let entry_bytes = serde_json::to_vec(&body(0, 16 * 1024))
            .expect("serialize")
            .len();
        let budget = entry_bytes * 3;
        let mut cache = HashMap::new();
        for i in 0..8 {
            report_cache_put_into(&mut cache, key(i), &body(i, 16 * 1024), budget, 256);
        }
        let total: usize = cache.values().map(|entry| entry.bytes).sum();
        assert!(
            total <= budget,
            "many large entries stay within the byte budget: {total} > {budget}"
        );
        assert_eq!(cache.len(), 3, "oldest entries are evicted for the budget");
        assert!(!cache.contains_key(&key(0)));
        assert!(!cache.contains_key(&key(4)));
        assert!(cache.contains_key(&key(7)), "newest entry retained");

        // Replacing an existing key does not double-count its bytes.
        report_cache_put_into(&mut cache, key(7), &body(7, 16 * 1024), budget, 256);
        let total: usize = cache.values().map(|entry| entry.bytes).sum();
        assert!(total <= budget);
        assert_eq!(cache.len(), 3);

        // A body larger than the whole budget is not cached at all.
        report_cache_put_into(&mut cache, key(99), &body(99, budget + 1), budget, 256);
        assert!(!cache.contains_key(&key(99)));
        let total: usize = cache.values().map(|entry| entry.bytes).sum();
        assert!(total <= budget);
    }

    #[tokio::test]
    async fn analytics_authz_and_settings_toggle() {
        let h = Harness::new().await;
        let app = h.seed_app("shop").await;
        let other = h.seed_app("other").await;
        let router = void_router(&h.state);

        // Missing bearer -> 401 from the shared grant middleware.
        let uri = format!("/projects/{}/analytics", app.id);
        let (status, _) = send(&router, "GET", &uri, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // A project grant only reaches its own project (scope before existence).
        let other_token = mint(&h, vec![Scope::ProjectRead], Some(&other.id)).await;
        let (status, body) = send(&router, "GET", &uri, Some(&other_token), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "forbidden");

        let read_token = mint(&h, vec![Scope::ProjectRead], Some(&app.id)).await;
        let (status, _) = send(&router, "GET", &uri, Some(&read_token), None).await;
        assert_eq!(status, StatusCode::OK);

        // Reads cannot change the setting; the toggle needs project:deploy.
        let settings_uri = format!("/projects/{}/analytics/settings", app.id);
        let (status, _) = send(
            &router,
            "PUT",
            &settings_uri,
            Some(&read_token),
            Some(r#"{"enabled":false}"#),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let deploy_token = mint(&h, vec![Scope::ProjectDeploy], Some(&app.id)).await;
        let (status, body) = send(
            &router,
            "PUT",
            &settings_uri,
            Some(&deploy_token),
            Some(r#"{"enabled":false}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({"projectId": app.id, "enabled": false}));

        let (status, body) = send(&router, "GET", &uri, Some(&read_token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["enabled"], false);

        // The mutation audited under the project.
        let audits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log \
             WHERE action = 'void.project.analytics' AND project_id = ? AND outcome = 'ok'",
        )
        .bind(&app.id)
        .fetch_one(&h.state.pool)
        .await
        .expect("audit count");
        assert_eq!(audits, 1);

        // Turn back on, and check the request body validation shapes.
        let (status, body) = send(
            &router,
            "PUT",
            &settings_uri,
            Some(&deploy_token),
            Some(r#"{"enabled":true}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["enabled"], true);

        let (status, body) = send(
            &router,
            "PUT",
            &settings_uri,
            Some(&deploy_token),
            Some("not json"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "a JSON body is required");
        let (status, body) = send(
            &router,
            "PUT",
            &settings_uri,
            Some(&deploy_token),
            Some(r#"{"enabled":"yes"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "enabled must be a boolean");
        h.finish().await;
    }
}
