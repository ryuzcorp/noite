//! `GET /projects/:id/requests`: the project's edge request feed for
//! `void project requests [--status 5xx] [--range] [--json]`.
//!
//! Wire (stock `void` 1.17.1): `GET /projects/:id/requests?since&limit&status`
//! → `{data: [{timestamp, type, method, status, bytes, durationMs, host,
//! path, userAgent}], runtimeLogs?}` oldest first. `since` is a range (`15m`,
//! `2h`, `3d`, default `1h`); `status` is `all` (or absent), a class (`5xx`)
//! or an exact code; `host`/`path`/`userAgent` are the visitor request's
//! host, query-less path and raw user agent (`""` when not recorded).
//! `runtimeLogs: "minimal"` is returned when the instance's `runtime_logs`
//! setting is `minimal`, in which case only the host is kept and path/user
//! agent read empty.
//!
//! The source is the runner's own Caddy access log — the same file the
//! metrics ingest tails — read per request and attributed by Host to this
//! app's tenant, legacy environment, canonical flat preview hosts and
//! verified custom domains (`app_domain`, the edge's routing source of truth;
//! `domain_cf` only tracks the Cloudflare object). Edge-generated responses
//! count: unlike the metrics counters (which only fold lines the fleet's
//! `reverse_proxy` answered), this feed includes gate refusals, edge 429s
//! and error pages, which is exactly the CLI's contract (edge-generated 5xx
//! included). Tenant and legacy-environment hosts win over custom domains and
//! flat preview hosts, matching the edge's precedence. A flat host is
//! attributed only when it is exactly the hostname computed from this app's
//! own environment rows and no tenant slug or verified custom domain owns it
//! (the edge serves that owner there), so a sibling project's host never
//! leaks in.
//!
//! Bounded: the read takes the file's last megabyte, skips unparseable
//! lines, caps scanned lines, and clamps `limit` into `1..=1000`. A missing
//! or unreadable access log reads as no requests, never a 500 — the edge
//! may legitimately have no log in some installs.

use std::collections::{HashMap, HashSet};

use axum::{
    extract::{Extension, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    authority::{Access, Scope},
    db,
    edge::{
        edge::{normalize_edge_host, parse_edge_slug, parse_env_host},
        preview_auth::{flat_host_shadowed, unique_flat_hosts, FlatHostEnv},
    },
    models, AppState,
};

use super::{
    projects::app_scoped,
    remotedb::{parse_limit, parse_range_ms},
};

/// Last megabyte of the access log scanned per request: Caddy JSON lines
/// are ~1 KiB, so this covers thousands of requests without holding the
/// whole (up to 2 MiB, mid-truncate more) file.
const TAIL_BYTES: u64 = 1024 * 1024;
/// Cap on parsed lines per request: one malformed-JSON skip each, and the
/// filter below is a single pass.
const MAX_SCANNED_LINES: usize = 10_000;
/// Instance setting that switches runtime logs to minimal mode (paths and
/// user agents are not recorded/returned).
const RUNTIME_LOGS_SETTING: &str = "runtime_logs";

#[derive(Deserialize)]
pub(crate) struct RequestsQuery {
    since: Option<String>,
    limit: Option<String>,
    status: Option<String>,
}

/// Whether the instance's runtime-logs setting hides paths/user agents.
pub(crate) async fn runtime_logs_minimal(pool: &sqlx::SqlitePool) -> bool {
    db::get_setting(pool, RUNTIME_LOGS_SETTING)
        .await
        .ok()
        .flatten()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("minimal"))
}

pub(crate) struct StatusFilter {
    /// `None` reads as unfiltered (`all` or absent); `Some(class)` matches
    /// the status class digit, `Some(exact)` the full code.
    pub(crate) class: Option<char>,
    pub(crate) exact: Option<String>,
}

pub(crate) fn parse_status_filter(raw: Option<&str>) -> Result<StatusFilter, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(StatusFilter {
            class: None,
            exact: None,
        });
    };
    if raw == "all" {
        return Ok(StatusFilter {
            class: None,
            exact: None,
        });
    }
    let bytes = raw.as_bytes();
    if bytes.len() == 3 && bytes[1] == b'x' && bytes[2] == b'x' && matches!(bytes[0], b'1'..=b'5') {
        return Ok(StatusFilter {
            class: Some(bytes[0] as char),
            exact: None,
        });
    }
    if bytes.len() == 3
        && bytes.iter().all(|b| b.is_ascii_digit())
        && matches!(bytes[0], b'1'..=b'5')
    {
        return Ok(StatusFilter {
            class: None,
            exact: Some(raw.to_string()),
        });
    }
    Err("invalid status parameter, use a class like 5xx or an exact code like 500".to_string())
}

/// One parsed Caddy access-log line, independent of attribution.
pub(crate) struct AccessRecord {
    pub ts_ms: i64,
    pub host: String,
    pub path: Option<String>,
    pub user_agent: Option<String>,
    pub method: String,
    pub status: i64,
    pub bytes: i64,
    pub duration_ms: Option<i64>,
    /// `Cf-Ipcountry` when the peer is the loopback forwarding path or a
    /// trusted Cloudflare proxy (never an arbitrary public peer).
    pub country: Option<String>,
    /// Cloudflare colo code from `Cf-Ray`, same trust rule.
    pub colo: Option<String>,
    /// Whether the fleet's own reverse_proxy answered this request.
    pub served: bool,
}

/// First value of a Caddy JSON header (arrays) or the plain string.
fn first_header<'a>(value: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    let header = value.pointer(&format!("/request/headers/{name}"))?;
    let raw = if let Some(arr) = header.as_array() {
        arr.first().and_then(|v| v.as_str())
    } else {
        header.as_str()
    }?;
    if raw.is_empty() {
        None
    } else {
        Some(raw)
    }
}

/// Parse the fields the Void request/log surfaces read. Missing a valid
/// timestamp or status drops the line; malformed authorities drop it too.
pub(crate) fn parse_access_record(line: &str) -> Option<AccessRecord> {
    parse_access_record_with_cfg(line, None)
}

/// Parse one access-log line with the runner config available for edge
/// attribution: whether the fleet answered (`served`) and, when the peer is
/// the loopback path or a trusted Cloudflare proxy, the country and colo.
pub(crate) fn parse_access_record_with_cfg(
    line: &str,
    cfg: Option<&crate::config::Config>,
) -> Option<AccessRecord> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    let raw_host = value
        .pointer("/request/host")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    // One normalization for every shape, as the Go edge applies before it
    // matches a Host: a dotted tenant host must not miss its route and be
    // read as another app's (or a flat preview's) line, while a malformed
    // authority (leading dot, repeated terminal dots, extra colon,
    // whitespace) names no served route and is skipped.
    let host = normalize_edge_host(raw_host)?;
    let ts = value.pointer("/ts").and_then(|v| v.as_f64()).unwrap_or(0.0);
    if ts <= 0.0 {
        return None;
    }
    let ts_ms = (ts * 1000.0).round() as i64;
    let status = value
        .pointer("/status")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if status <= 0 {
        return None;
    }
    let method = value
        .pointer("/request/method")
        .and_then(|v| v.as_str())
        .unwrap_or("-")
        .chars()
        .take(16)
        .collect::<String>();
    let duration_ms = value
        .pointer("/duration")
        .and_then(|v| v.as_f64())
        .map(|secs| (secs * 1000.0).round().max(0.0) as i64);
    let bytes = value
        .pointer("/size")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .max(0);
    let path = value
        .pointer("/request/uri")
        .and_then(|v| v.as_str())
        .map(|uri| {
            let path = uri.split('?').next().unwrap_or("");
            let path = if path.is_empty() { "/" } else { path };
            path.chars().take(2048).collect::<String>()
        });
    let user_agent =
        first_header(&value, "User-Agent").map(|ua| ua.chars().take(1024).collect::<String>());
    let (country, colo, served) = match cfg {
        Some(cfg) => {
            let trusted = crate::telemetry::accesslog::remote_ip_trusted(cfg, &value);
            let country = trusted
                .then(|| first_header(&value, "Cf-Ipcountry"))
                .flatten()
                .map(|code| code.chars().take(8).collect::<String>());
            let colo = trusted
                .then(|| first_header(&value, "Cf-Ray"))
                .flatten()
                .and_then(|ray| {
                    ray.rsplit_once('-')
                        .map(|(_, colo)| colo.trim().to_string())
                })
                .filter(|colo| {
                    colo.len() == 3 && colo.bytes().all(|byte| byte.is_ascii_alphanumeric())
                })
                .map(|colo| colo.to_ascii_uppercase());
            let served = crate::telemetry::accesslog::served_by_fleet(&value, cfg);
            (country, colo, served)
        }
        None => (None, None, true),
    };
    Some(AccessRecord {
        ts_ms,
        host,
        path,
        user_agent,
        method,
        status,
        bytes,
        duration_ms,
        country,
        colo,
        served,
    })
}

/// Routed hosts owned by this app: tenant/legacy-env bases, canonical flat
/// preview hosts (per environment too, for log scope isolation), and
/// verified custom domains.
pub(crate) struct OwnedHosts {
    slug: String,
    bases: Vec<String>,
    custom: HashSet<String>,
    flat: HashSet<String>,
    flat_by_env: HashMap<String, HashSet<String>>,
}

impl OwnedHosts {
    /// Whether `host` is any host this app serves (tenant, legacy env,
    /// verified custom domain, or a unique unshadowed flat preview host).
    /// Precedence matches the edge: tenant, legacy environment, custom,
    /// flat.
    pub(crate) fn owns(&self, raw_host: &str) -> bool {
        let Some(host) = normalize_edge_host(raw_host) else {
            return false;
        };
        // A canonical flat host parses as a single-label slug shape, so the
        // exact flat set check comes before the tenant parse. A host shadowed
        // by a real tenant or verified custom domain is already absent from
        // the flat set (`owned_hosts`), so the tenant parse still wins there.
        if self.flat.contains(&host) {
            return true;
        }
        if self.custom.contains(&host) {
            return true;
        }
        if let Some(slug) = parse_edge_slug(&host, &self.bases) {
            return slug == self.slug;
        }
        if let Some((slug, _label)) = parse_env_host(&host, &self.bases) {
            return slug == self.slug;
        }
        false
    }

    /// Production hosts only: the tenant host and verified custom domains
    /// (never preview environments or flat preview hosts).
    pub(super) fn owns_production(&self, raw_host: &str) -> bool {
        let Some(host) = normalize_edge_host(raw_host) else {
            return false;
        };
        if let Some(slug) = parse_edge_slug(&host, &self.bases) {
            return slug == self.slug;
        }
        if parse_env_host(&host, &self.bases).is_some() {
            return false;
        }
        self.custom.contains(&host)
    }

    /// One preview environment's own hosts: its legacy environment hostname
    /// and its canonical flat preview hostname(s). Tenant and custom routes
    /// win over flat preview hosts on the edge.
    pub(super) fn owns_env(&self, raw_host: &str, env_id: &str, env_label: &str) -> bool {
        let Some(host) = normalize_edge_host(raw_host) else {
            return false;
        };
        if self
            .flat_by_env
            .get(env_id)
            .is_some_and(|hosts| hosts.contains(&host))
        {
            return true;
        }
        if parse_edge_slug(&host, &self.bases).is_some() {
            // Tenant hosts are production, never a preview env.
            return false;
        }
        if let Some((slug, label)) = parse_env_host(&host, &self.bases) {
            return slug == self.slug && label == env_label;
        }
        // Custom domains are production even when they collide with a
        // shadowed flat label.
        false
    }
}

/// Build this app's owned host inventory. Ownership of flat hosts comes from
/// the whole routed inventory (every environment row, parked ones included):
/// a hostname another row renders — a same-ref duplicate, or two projects
/// whose slug prefix and 32-bit hash coincide — is ambiguous and excluded, so
/// neither project can select the same log lines. A host a tenant slug or
/// verified custom domain owns is excluded the same way the edge gives it
/// precedence (`flat_host_shadowed`). One environment-route read plus one
/// shadow check per owned host per read.
pub(crate) async fn owned_hosts(state: &AppState, app: &models::App) -> OwnedHosts {
    let bases = state.config.tenant_bases();
    let mut flat = HashSet::new();
    let mut flat_by_env: HashMap<String, HashSet<String>> = HashMap::new();
    if let Ok(envs) = db::list_environment_routes(&state.pool).await {
        let rows: Vec<FlatHostEnv<'_>> = envs
            .iter()
            .map(|env| FlatHostEnv {
                slug: &env.app_slug,
                app_id: &env.app_id,
                environment_id: &env.id,
                git_ref: &env.git_ref,
            })
            .collect();
        for (host, (owner, environment)) in unique_flat_hosts(&rows, &bases) {
            if owner != app.id {
                continue;
            }
            // A read failure fails closed: an unattributed flat host reads as
            // no requests/logs, never as another owner's traffic.
            if flat_host_shadowed(&state.pool, &bases, &host)
                .await
                .unwrap_or(true)
            {
                continue;
            }
            flat.insert(host.clone());
            flat_by_env.entry(environment).or_default().insert(host);
        }
    }
    let custom = db::list_domains_for(&state.pool, &app.id)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|domain| domain.is_verified())
        .filter_map(|domain| normalize_edge_host(&domain.hostname))
        .collect();
    OwnedHosts {
        slug: app.slug.clone(),
        bases,
        custom,
        flat,
        flat_by_env,
    }
}

/// One attributed access record as the CLI's `RequestEntry` object.
fn request_entry(
    record: &AccessRecord,
    owner: &str,
    cutoff_ms: i64,
    filter: &StatusFilter,
    minimal: bool,
) -> Option<serde_json::Value> {
    if record.ts_ms < cutoff_ms {
        return None;
    }
    let status_text = record.status.to_string();
    if let Some(exact) = &filter.exact {
        if *exact != status_text {
            return None;
        }
    }
    if let Some(class) = filter.class {
        if !status_text.starts_with(class) {
            return None;
        }
    }
    let timestamp = chrono::DateTime::from_timestamp_millis(record.ts_ms)
        .map(|ts| ts.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default();
    Some(json!({
        "timestamp": timestamp,
        // The platform classifies request kinds server-side; the runner has
        // no equivalent taxonomy, so every line reads as a plain request.
        "type": "request",
        "method": record.method,
        "status": status_text,
        "bytes": record.bytes,
        "durationMs": record.duration_ms,
        "host": owner,
        "path": if minimal { "" } else { record.path.as_deref().unwrap_or("") },
        "userAgent": if minimal { "" } else { record.user_agent.as_deref().unwrap_or("") },
    }))
}

/// Read the last bounded chunk of the Caddy access log off the async workers.
/// A missing/unreadable log reads as empty, never a request failure.
pub(crate) async fn read_access_log(cfg: &crate::config::Config) -> Vec<u8> {
    let path = crate::telemetry::accesslog::access_log_path(cfg);
    tokio::task::spawn_blocking(move || -> Vec<u8> {
        let meta = std::fs::metadata(&path).ok();
        let len = meta.map(|m| m.len()).unwrap_or(0);
        if len == 0 {
            return Vec::new();
        }
        let Ok(mut file) = std::fs::File::open(&path) else {
            return Vec::new();
        };
        use std::io::{Read, Seek, SeekFrom};
        let start = len.saturating_sub(TAIL_BYTES);
        if file.seek(SeekFrom::Start(start)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::new();
        if file.take(TAIL_BYTES + 4096).read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        buf
    })
    .await
    .unwrap_or_default()
}

/// Iterate the complete lines of a tail buffer, dropping a leading partial
/// line when the read started mid-file.
pub(crate) fn tail_lines(bytes: &[u8]) -> impl Iterator<Item = &str> {
    let text = std::str::from_utf8(bytes).unwrap_or("");
    let mut lines = text.lines();
    if (bytes.len() as u64) >= TAIL_BYTES && !text.starts_with('{') {
        lines.next();
    }
    lines.take(MAX_SCANNED_LINES)
}

pub async fn requests_handler(
    State(state): State<AppState>,
    Extension(access): Extension<Access>,
    Path(id): Path<String>,
    Query(query): Query<RequestsQuery>,
) -> impl IntoResponse {
    let app = match app_scoped(&state.pool, &access, Scope::ProjectRead, &id).await {
        Ok(app) => app,
        Err(res) => return res,
    };
    let Some(range_ms) = parse_range_ms(query.since.as_deref().unwrap_or("1h")) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid since parameter, use format like 15m, 2h, 3d"})),
        )
            .into_response();
    };
    let Some(limit) = parse_limit(query.limit.as_deref(), 200) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid limit parameter, use a positive integer"})),
        )
            .into_response();
    };
    let filter = match parse_status_filter(query.status.as_deref()) {
        Ok(filter) => filter,
        Err(message) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"error": message}))).into_response()
        }
    };
    let minimal = runtime_logs_minimal(&state.pool).await;
    let cutoff_ms = chrono::Utc::now().timestamp_millis() - range_ms;
    let ownership = owned_hosts(&state, &app).await;
    let bytes = read_access_log(&state.config).await;
    let mut response = json!({"data": []});
    if minimal {
        response["runtimeLogs"] = json!("minimal");
    }
    if bytes.is_empty() {
        return (StatusCode::OK, Json(response)).into_response();
    }
    let mut entries = Vec::new();
    // Chronological file, oldest first: skip a leading partial line (the
    // tail cut lands mid-line), then filter in one pass.
    for line in tail_lines(&bytes) {
        let Some(record) = parse_access_record(line) else {
            continue;
        };
        if !ownership.owns(&record.host) {
            continue;
        }
        if let Some(entry) = request_entry(&record, &record.host, cutoff_ms, &filter, minimal) {
            entries.push(entry);
        }
    }
    // Newest `limit`, oldest first — the platform's DESC-then-reverse.
    if entries.len() > limit as usize {
        entries.drain(..entries.len() - limit as usize);
    }
    response["data"] = json!(entries);
    (StatusCode::OK, Json(response)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_filter() -> StatusFilter {
        StatusFilter {
            class: None,
            exact: None,
        }
    }

    fn line(host: &str, status: i64, ts: f64) -> String {
        serde_json::json!({
            "ts": ts,
            "status": status,
            "duration": 0.012,
            "size": 512,
            "request": {
                "host": host,
                "method": "GET",
                "uri": "/x?q=1",
                "headers": {"User-Agent": ["curl/8.0"]},
            },
        })
        .to_string()
    }

    fn ownership(slug: &str, bases: &[String], flat: HashSet<String>) -> OwnedHosts {
        OwnedHosts {
            slug: slug.to_string(),
            bases: bases.to_vec(),
            custom: HashSet::new(),
            flat,
            flat_by_env: HashMap::new(),
        }
    }

    fn parse(
        line: &str,
        ownership: &OwnedHosts,
        cutoff_ms: i64,
        filter: &StatusFilter,
        minimal: bool,
    ) -> Option<serde_json::Value> {
        let record = parse_access_record(line)?;
        if !ownership.owns(&record.host) {
            return None;
        }
        request_entry(&record, &record.host, cutoff_ms, filter, minimal)
    }

    #[test]
    fn status_filter_parses_classes_and_codes() {
        assert!(parse_status_filter(None).unwrap().class.is_none());
        assert!(parse_status_filter(Some("all")).unwrap().class.is_none());
        assert_eq!(parse_status_filter(Some("5xx")).unwrap().class, Some('5'));
        assert_eq!(
            parse_status_filter(Some("404")).unwrap().exact.as_deref(),
            Some("404")
        );
        assert!(parse_status_filter(Some("6xx")).is_err());
        assert!(parse_status_filter(Some("50")).is_err());
        assert!(parse_status_filter(Some("ok")).is_err());
    }

    #[test]
    fn tenant_host_attributes_and_filters() {
        let bases = vec!["localhost".to_string()];
        let owner = ownership("my-app", &bases, HashSet::new());
        let entry = parse(
            &line("my-app.localhost", 502, 1_800_000_000.0),
            &owner,
            0,
            &StatusFilter {
                class: Some('5'),
                exact: None,
            },
            false,
        )
        .expect("tenant 5xx passes the class filter");
        assert_eq!(entry["method"], "GET");
        assert_eq!(entry["status"], "502");
        assert_eq!(entry["type"], "request");
        assert_eq!(entry["host"], "my-app.localhost");
        assert_eq!(entry["path"], "/x");
        assert_eq!(entry["userAgent"], "curl/8.0");
        // Minimal logs keep host but hide path/user agent.
        let minimal = parse(
            &line("my-app.localhost", 200, 1_800_000_000.0),
            &owner,
            0,
            &no_filter(),
            true,
        )
        .expect("minimal entry");
        assert_eq!(minimal["host"], "my-app.localhost");
        assert_eq!(minimal["path"], "");
        assert_eq!(minimal["userAgent"], "");
        // The edge normalizes a trailing dot before matching, so the same
        // dotted tenant host belongs to this app (and a port changes nothing).
        for host in ["my-app.localhost.", "my-app.localhost.:9443"] {
            assert!(
                parse(
                    &line(host, 200, 1_800_000_000.0),
                    &owner,
                    0,
                    &no_filter(),
                    false,
                )
                .is_some(),
                "the dotted tenant host attributes: {host}"
            );
        }
        // Malformed authorities name no served route: a leading dot,
        // repeated terminal dots, an extra colon or whitespace never gets
        // trimmed into this app's tenant host.
        for host in [
            ".my-app.localhost",
            "my-app.localhost..",
            "my-app.localhost:80:90",
            " my-app.localhost",
            "my-app.localhost ",
        ] {
            assert!(
                parse(
                    &line(host, 200, 1_800_000_000.0),
                    &owner,
                    0,
                    &no_filter(),
                    false,
                )
                .is_none(),
                "malformed authority never attributes: {host:?}"
            );
        }
        // Another app's host never attributes.
        assert!(parse(
            &line("other.localhost", 502, 1_800_000_000.0),
            &owner,
            0,
            &no_filter(),
            false,
        )
        .is_none());
        // The class filter drops non-matching statuses.
        assert!(parse(
            &line("my-app.localhost", 200, 1_800_000_000.0),
            &owner,
            0,
            &StatusFilter {
                class: Some('5'),
                exact: None,
            },
            false,
        )
        .is_none());
    }

    #[test]
    fn env_host_attributes_to_the_app() {
        let bases = vec!["localhost".to_string()];
        let owner = ownership("my-app", &bases, HashSet::new());
        assert!(parse(
            &line("preview.my-app.localhost", 200, 1_800_000_000.0),
            &owner,
            0,
            &no_filter(),
            false,
        )
        .is_some());
    }

    #[test]
    fn verified_custom_domain_attributes_with_edge_precedence() {
        let bases = vec!["localhost".to_string()];
        let mut owner = ownership("my-app", &bases, HashSet::new());
        owner.custom.insert("www.example.com".to_string());
        assert!(parse(
            &line("www.example.com", 200, 1_800_000_000.0),
            &owner,
            0,
            &no_filter(),
            false,
        )
        .is_some());
        assert!(owner.owns_production("www.example.com"));
        assert!(owner.owns_production("my-app.localhost"));
        assert!(owner.owns("www.example.com."));
        assert!(!owner.owns_production("feat.my-app.localhost"));
        // Preview env ownership includes env hosts/flat only; custom and
        // tenant hosts are never a preview env's.
        assert!(owner.owns_env("feat.my-app.localhost", "env-1", "feat"));
        assert!(!owner.owns_env("www.example.com", "env-1", "feat"));
        assert!(!owner.owns_env("my-app.localhost", "env-1", "feat"));
    }

    #[test]
    fn flat_host_attributes_only_when_it_is_this_apps_own() {
        let bases = vec!["localhost".to_string()];
        let base = bases.first().expect("base");
        let own = crate::edge::preview_auth::flat_preview_hostname(
            "my-app",
            "app-1",
            "refs/heads/feat-x",
            base,
        );
        let sibling = crate::edge::preview_auth::flat_preview_hostname(
            "other",
            "app-2",
            "refs/heads/feat-x",
            base,
        );
        let unknown = crate::edge::preview_auth::flat_preview_hostname(
            "my-app",
            "app-1",
            "refs/heads/nope",
            base,
        );
        let own_set = HashSet::from([own.clone()]);
        let owner = ownership("my-app", &bases, own_set);
        // The exact canonical host is this app's, with or without a port.
        for host in [own.clone(), format!("{own}:9443")] {
            assert!(
                parse(
                    &line(&host, 200, 1_800_000_000.0),
                    &owner,
                    0,
                    &no_filter(),
                    false,
                )
                .is_some(),
                "own flat host attributes: {host}"
            );
        }
        for host in [&sibling, &unknown] {
            assert!(
                parse(
                    &line(host, 200, 1_800_000_000.0),
                    &owner,
                    0,
                    &no_filter(),
                    false,
                )
                .is_none(),
                "a sibling or unknown flat host never attributes: {host}"
            );
        }
        // A sibling project's read never sees this app's host either.
        let sibling_owner = ownership("other", &bases, HashSet::from([sibling.clone()]));
        assert!(parse(
            &line(&own, 200, 1_800_000_000.0),
            &sibling_owner,
            0,
            &no_filter(),
            false,
        )
        .is_none());
    }

    #[test]
    fn a_shadowed_flat_host_is_not_this_apps() {
        // The set `owned_hosts` builds leaves out a host a tenant slug or
        // verified custom domain owns; the parser must then skip it even
        // though it is the canonical hostname for our own environment row.
        let bases = vec!["localhost".to_string()];
        let base = bases.first().expect("base");
        let shadowed = crate::edge::preview_auth::flat_preview_hostname(
            "my-app",
            "app-1",
            "refs/heads/feat-x",
            base,
        );
        let owner = ownership("my-app", &bases, HashSet::new());
        assert!(parse(
            &line(&shadowed, 200, 1_800_000_000.0),
            &owner,
            0,
            &no_filter(),
            false,
        )
        .is_none());
    }

    #[tokio::test]
    async fn runtime_logs_setting_switches_minimal_mode() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("pool");
        sqlx::raw_sql(include_str!("../../../schema.sql"))
            .execute(&pool)
            .await
            .expect("schema");
        assert!(!runtime_logs_minimal(&pool).await);
        db::set_setting(&pool, RUNTIME_LOGS_SETTING, "minimal")
            .await
            .expect("setting");
        assert!(runtime_logs_minimal(&pool).await);
    }
}
